use std::{
	collections::{HashMap, HashSet},
	path::PathBuf,
	sync::{Arc, Mutex},
	time::Duration,
};

use tokio::sync::Semaphore;
use tracing::{error, info, warn};
use twilight_http::{client::InteractionClient, Client};
use twilight_model::{
	application::{
		command::{Command, CommandType},
		interaction::{
			application_command::CommandOptionValue, modal::ModalInteractionComponent,
			InteractionContextType, InteractionData,
		},
	},
	channel::message::{
		component::{ButtonStyle, TextInput, TextInputStyle},
		AllowedMentions, Component, MessageFlags,
	},
	gateway::payload::incoming::InteractionCreate,
	http::{
		attachment::Attachment,
		interaction::{InteractionResponse, InteractionResponseType},
	},
	id::{
		marker::{ApplicationMarker, InteractionMarker, UserMarker},
		Id,
	},
	oauth::ApplicationIntegrationType,
};
use twilight_util::builder::{
	command::{CommandBuilder, StringBuilder},
	interaction_response::{ChannelMessageBuilder, ModalBuilder},
	message::{ActionRowBuilder, ButtonBuilder},
};

use crate::{
	command::CommandHandler,
	config::{Config, Typst as TypstConfig},
	integration::{
		init_typst_cgroup, render_in_worker, PageWidth, RenderError, RenderOptions, RenderOutput,
		Theme,
	},
};

struct FailedCodeEntry {
	generation: u64,
	code: String,
}

#[derive(Default)]
struct FailedCodeStore {
	next_generation: u64,
	entries: HashMap<Id<UserMarker>, FailedCodeEntry>,
}

type TypstInFlight = Arc<Mutex<HashSet<Id<UserMarker>>>>;

const COMMAND_NAME: &str = "typst";
const THEME_OPTION_NAME: &str = "theme";
const WIDTH_OPTION_NAME: &str = "width";
const MODAL_CUSTOM_ID_PREFIX: &str = "typst_modal";
const MODAL_TITLE: &str = "Typst";
const CODE_INPUT_ID: &str = "code";
const CODE_INPUT_LABEL: &str = "Typst code";
const CODE_INPUT_MIN_LENGTH: u16 = 1;
const CODE_INPUT_MAX_LENGTH: u16 = 4000;
const EDIT_BUTTON_ID_PREFIX: &str = "typst_edit";
const ATTACHMENT_NAME: &str = "typst.webp";
const INTERNAL_ERROR_MESSAGE: &str = "Rendering failed.";
const FAST_RESPONSE_TIMEOUT: Duration = Duration::from_millis(2500);
const PERMIT_TIMEOUT: Duration = Duration::from_secs(10);
const FAILED_CODE_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Clone)]
pub(super) struct TypstState {
	cgroup_dir: Arc<PathBuf>,
	semaphore: Arc<Semaphore>,
	in_flight: TypstInFlight,
	failed_codes: Arc<Mutex<FailedCodeStore>>,
}

impl TypstState {
	pub(super) fn new(config: &TypstConfig) -> Self {
		Self {
			cgroup_dir: Arc::new(init_typst_cgroup()),
			semaphore: Arc::new(Semaphore::new(config.max_concurrent)),
			in_flight: Arc::new(Mutex::new(HashSet::new())),
			failed_codes: Arc::new(Mutex::new(FailedCodeStore::default())),
		}
	}

	fn save_failed_code(&self, user_id: Id<UserMarker>, code: String) {
		let generation = {
			let mut store = self.failed_codes.lock().unwrap();
			store.next_generation = store.next_generation.wrapping_add(1);
			let generation = store.next_generation;
			store
				.entries
				.insert(user_id, FailedCodeEntry { generation, code });
			generation
		};
		let failed_codes = self.failed_codes.clone();
		tokio::spawn(async move {
			tokio::time::sleep(FAILED_CODE_TTL).await;
			let mut store = failed_codes.lock().unwrap();
			if store
				.entries
				.get(&user_id)
				.is_some_and(|entry| entry.generation == generation)
			{
				store.entries.remove(&user_id);
			}
		});
	}

	fn clear_failed_code(&self, user_id: Id<UserMarker>) {
		self.failed_codes.lock().unwrap().entries.remove(&user_id);
	}

	fn get_failed_code(&self, user_id: Id<UserMarker>) -> Option<String> {
		self.failed_codes
			.lock()
			.unwrap()
			.entries
			.get(&user_id)
			.map(|entry| entry.code.clone())
	}
}

pub(super) fn command() -> Command {
	CommandBuilder::new(COMMAND_NAME, "Render Typst code", CommandType::ChatInput)
		.integration_types([
			ApplicationIntegrationType::GuildInstall,
			ApplicationIntegrationType::UserInstall,
		])
		.contexts([
			InteractionContextType::Guild,
			InteractionContextType::BotDm,
			InteractionContextType::PrivateChannel,
		])
		.option(
			StringBuilder::new(THEME_OPTION_NAME, "Background and text theme").choices([
				(Theme::Dark.as_str(), Theme::Dark.as_str()),
				(Theme::White.as_str(), Theme::White.as_str()),
				(Theme::Transparent.as_str(), Theme::Transparent.as_str()),
			]),
		)
		.option(
			StringBuilder::new(WIDTH_OPTION_NAME, "Page width mode").choices([
				(PageWidth::Default.as_str(), PageWidth::Default.as_str()),
				(PageWidth::Auto.as_str(), PageWidth::Auto.as_str()),
			]),
		)
		.build()
}

pub(super) struct TypstCommand {
	application_id: Id<ApplicationMarker>,
	interaction_id: Id<InteractionMarker>,
	user_id: Option<Id<UserMarker>>,
	token: String,
	action: TypstAction,
	config: Arc<Config>,
	client: Arc<Client>,
	state: TypstState,
}

enum TypstAction {
	OpenModal {
		options: RenderOptions,
	},
	SubmitModal {
		code: String,
		options: RenderOptions,
	},
	Edit {
		options: RenderOptions,
	},
}

struct InFlightGuard {
	in_flight: TypstInFlight,
	user_id: Id<UserMarker>,
}

impl InFlightGuard {
	fn acquire(in_flight: &TypstInFlight, user_id: Id<UserMarker>) -> Option<Self> {
		in_flight.lock().unwrap().insert(user_id).then(|| Self {
			in_flight: in_flight.clone(),
			user_id,
		})
	}
}

impl Drop for InFlightGuard {
	fn drop(&mut self) {
		self.in_flight.lock().unwrap().remove(&self.user_id);
	}
}

fn format_custom_id(prefix: &str, options: RenderOptions) -> String {
	format!(
		"{prefix}:{}:{}",
		options.theme.as_str(),
		options.width.as_str()
	)
}

fn parse_custom_id(prefix: &str, custom_id: &str) -> Option<Result<RenderOptions, ()>> {
	let rest = custom_id.strip_prefix(prefix)?.strip_prefix(':')?;
	let mut parts = rest.split(':');
	let parsed = (|| {
		let theme = parts.next()?.parse::<Theme>().ok()?;
		let width = parts.next()?.parse::<PageWidth>().ok()?;
		if parts.next().is_some() {
			return None;
		}
		Some(RenderOptions { theme, width })
	})();
	Some(parsed.ok_or(()))
}

impl CommandHandler {
	pub(super) fn extract_typst(
		&self,
		application_id: Id<ApplicationMarker>,
		event: &InteractionCreate,
	) -> Option<TypstCommand> {
		let action = match event.data.as_ref()? {
			InteractionData::ApplicationCommand(data) if data.name == COMMAND_NAME => {
				let mut options = RenderOptions::default();
				for opt in &data.options {
					match (opt.name.as_str(), &opt.value) {
						(THEME_OPTION_NAME, CommandOptionValue::String(val)) => {
							let Ok(theme) = val.parse::<Theme>() else {
								error!(theme = %val, "unknown typst theme option");
								return None;
							};
							options.theme = theme;
						}
						(WIDTH_OPTION_NAME, CommandOptionValue::String(val)) => {
							let Ok(width) = val.parse::<PageWidth>() else {
								error!(width = %val, "unknown typst width option");
								return None;
							};
							options.width = width;
						}
						_ => {}
					}
				}
				TypstAction::OpenModal { options }
			}
			InteractionData::ModalSubmit(data) => {
				let options = match parse_custom_id(MODAL_CUSTOM_ID_PREFIX, &data.custom_id)? {
					Ok(options) => options,
					Err(()) => {
						error!(custom_id = %data.custom_id, "unknown typst modal custom_id");
						return None;
					}
				};
				let code = extract_modal_code(&data.components)?;
				TypstAction::SubmitModal { code, options }
			}
			InteractionData::MessageComponent(data) => {
				let options = match parse_custom_id(EDIT_BUTTON_ID_PREFIX, &data.custom_id)? {
					Ok(options) => options,
					Err(()) => {
						error!(custom_id = %data.custom_id, "unknown typst edit custom_id");
						return None;
					}
				};
				TypstAction::Edit { options }
			}
			_ => return None,
		};

		Some(TypstCommand {
			application_id,
			interaction_id: event.id,
			user_id: event.author_id(),
			token: event.token.clone(),
			action,
			config: self.config.clone(),
			client: self.client.clone(),
			state: self.typst.clone(),
		})
	}
}

fn extract_modal_code(components: &[ModalInteractionComponent]) -> Option<String> {
	for component in components {
		match component {
			ModalInteractionComponent::TextInput(input) if input.custom_id == CODE_INPUT_ID => {
				return Some(input.value.clone());
			}
			ModalInteractionComponent::ActionRow(row) => {
				if let Some(code) = extract_modal_code(&row.components) {
					return Some(code);
				}
			}
			ModalInteractionComponent::Label(label) => {
				if let Some(code) = extract_modal_code(std::slice::from_ref(&label.component)) {
					return Some(code);
				}
			}
			_ => {}
		}
	}
	None
}

#[allow(deprecated)]
fn modal_response(options: RenderOptions, prefill: Option<&str>) -> InteractionResponse {
	let value = prefill.filter(|s| !s.is_empty()).map(truncate_prefill);
	let input = Component::TextInput(TextInput {
		custom_id: CODE_INPUT_ID.to_owned(),
		id: None,
		label: Some(CODE_INPUT_LABEL.to_owned()),
		max_length: Some(CODE_INPUT_MAX_LENGTH),
		min_length: Some(CODE_INPUT_MIN_LENGTH),
		placeholder: None,
		required: Some(true),
		style: TextInputStyle::Paragraph,
		value,
	});
	let row = ActionRowBuilder::new().component(input).build();
	let custom_id = format_custom_id(MODAL_CUSTOM_ID_PREFIX, options);
	ModalBuilder::new(custom_id, MODAL_TITLE, [row]).build()
}

fn truncate_prefill(text: &str) -> String {
	let max = usize::from(CODE_INPUT_MAX_LENGTH);
	match text.char_indices().nth(max) {
		Some((byte_idx, _)) => text[..byte_idx].to_owned(),
		None => text.to_owned(),
	}
}

fn edit_button_row(options: RenderOptions) -> Component {
	Component::ActionRow(
		ActionRowBuilder::new()
			.component(
				ButtonBuilder::new(ButtonStyle::Secondary)
					.label("Edit")
					.custom_id(format_custom_id(EDIT_BUTTON_ID_PREFIX, options))
					.build(),
			)
			.build(),
	)
}

fn page_notice(output: &RenderOutput) -> Option<String> {
	(output.page_count > 1)
		.then(|| format!("Only the first page is shown ({} pages)", output.page_count))
}

impl TypstCommand {
	#[tracing::instrument(skip(self))]
	pub(super) async fn handle(self) {
		let client = self.client.clone();
		let interaction = client.interaction(self.application_id);
		match self.action {
			TypstAction::OpenModal { options } => {
				self.open_modal(&interaction, options, None).await
			}
			TypstAction::SubmitModal { ref code, options } => {
				self.submit_modal(&interaction, code, options).await;
			}
			TypstAction::Edit { options } => {
				let prefill = self
					.user_id
					.and_then(|user_id| self.state.get_failed_code(user_id));
				self.open_modal(&interaction, options, prefill.as_deref())
					.await;
			}
		}
	}

	async fn open_modal(
		&self,
		interaction: &InteractionClient<'_>,
		options: RenderOptions,
		prefill: Option<&str>,
	) {
		let modal = modal_response(options, prefill);
		if let Err(err) = interaction
			.create_response(self.interaction_id, &self.token, &modal)
			.await
		{
			error!(error = ?err, "failed to open typst modal");
		}
	}

	async fn submit_modal(
		&self,
		interaction: &InteractionClient<'_>,
		code: &str,
		options: RenderOptions,
	) {
		info!("rendering typst");

		let Some(user_id) = self.user_id else {
			error!("typst interaction missing invoking user id");
			self.respond_ephemeral_error(interaction, INTERNAL_ERROR_MESSAGE, None)
				.await;
			return;
		};
		let Some(_in_flight_guard) = InFlightGuard::acquire(&self.state.in_flight, user_id) else {
			let msg = "You already have a render in progress";
			warn!(error = msg, "typst render user error");
			self.respond_ephemeral_error(interaction, msg, None).await;
			return;
		};

		let render_id = format!("{}-{}", user_id.get(), self.interaction_id.get());
		let mut render_fut = std::pin::pin!(async {
			let Ok(permit_result) =
				tokio::time::timeout(PERMIT_TIMEOUT, self.state.semaphore.clone().acquire_owned())
					.await
			else {
				return Err(RenderError::User(
					"Renderer is busy, try again shortly".to_owned(),
				));
			};
			let Ok(_permit) = permit_result else {
				return Err(RenderError::Internal("render semaphore closed".into()));
			};
			render_in_worker(
				&self.config.typst,
				&self.state.cgroup_dir,
				&render_id,
				code,
				options,
			)
			.await
		});

		match tokio::time::timeout(FAST_RESPONSE_TIMEOUT, &mut render_fut).await {
			Ok(Ok(output)) => {
				self.state.clear_failed_code(user_id);
				let mut builder = ChannelMessageBuilder::new()
					.allowed_mentions(AllowedMentions::default())
					.attachments([Attachment::from_bytes(
						ATTACHMENT_NAME.to_owned(),
						output.webp.clone(),
						1,
					)]);
				if let Some(notice) = page_notice(&output) {
					builder = builder.content(notice);
				}
				let response = builder.build();
				if let Err(err) = interaction
					.create_response(self.interaction_id, &self.token, &response)
					.await
				{
					error!(error = ?err, "failed to respond with typst image");
				}
			}
			Ok(Err(err)) => {
				self.state.save_failed_code(user_id, code.to_owned());
				let msg = log_and_message(err);
				self.respond_ephemeral_error(interaction, &msg, Some(options))
					.await;
			}
			Err(_) => {
				let defer = InteractionResponse {
					kind: InteractionResponseType::DeferredChannelMessageWithSource,
					data: None,
				};
				if let Err(err) = interaction
					.create_response(self.interaction_id, &self.token, &defer)
					.await
				{
					error!(error = ?err, "failed to defer typst interaction");
					return;
				}

				match render_fut.await {
					Ok(output) => {
						self.state.clear_failed_code(user_id);
						let no_mentions = AllowedMentions::default();
						let notice = page_notice(&output);
						let attachments = [Attachment::from_bytes(
							ATTACHMENT_NAME.to_owned(),
							output.webp,
							1,
						)];
						let mut req = interaction
							.update_response(&self.token)
							.allowed_mentions(Some(&no_mentions))
							.attachments(&attachments);
						if let Some(notice) = notice.as_deref() {
							req = req.content(Some(notice));
						}
						if let Err(err) = req.await {
							error!(error = ?err, "failed to update deferred typst response");
							self.state.save_failed_code(user_id, code.to_owned());
							self.delete_and_followup_error(
								interaction,
								INTERNAL_ERROR_MESSAGE,
								options,
							)
							.await;
						}
					}
					Err(err) => {
						self.state.save_failed_code(user_id, code.to_owned());
						let msg = log_and_message(err);
						self.delete_and_followup_error(interaction, &msg, options)
							.await;
					}
				}
			}
		}
	}

	async fn respond_ephemeral_error(
		&self,
		interaction: &InteractionClient<'_>,
		message: &str,
		edit_options: Option<RenderOptions>,
	) {
		let mut builder = ChannelMessageBuilder::new()
			.allowed_mentions(AllowedMentions::default())
			.content(message)
			.flags(MessageFlags::EPHEMERAL);
		if let Some(options) = edit_options {
			builder = builder.components([edit_button_row(options)]);
		}
		let response = builder.build();
		if let Err(err) = interaction
			.create_response(self.interaction_id, &self.token, &response)
			.await
		{
			error!(error = ?err, "failed to send typst error response");
		}
	}

	async fn delete_and_followup_error(
		&self,
		interaction: &InteractionClient<'_>,
		message: &str,
		options: RenderOptions,
	) {
		if let Err(err) = interaction.delete_response(&self.token).await {
			error!(error = ?err, "failed to delete deferred typst response");
		}
		let no_mentions = AllowedMentions::default();
		let components = [edit_button_row(options)];
		if let Err(err) = interaction
			.create_followup(&self.token)
			.allowed_mentions(Some(&no_mentions))
			.content(message)
			.flags(MessageFlags::EPHEMERAL)
			.components(&components)
			.await
		{
			error!(error = ?err, "failed to send typst error followup");
		}
	}
}

fn log_and_message(err: RenderError) -> String {
	match err {
		RenderError::User(msg) => {
			warn!(error = %msg, "typst render user error");
			msg
		}
		RenderError::Internal(err) => {
			error!(error = %err, "typst render internal error");
			INTERNAL_ERROR_MESSAGE.to_owned()
		}
	}
}

#[cfg(test)]
mod tests {
	use twilight_model::application::command::CommandOptionChoiceValue;

	use super::*;

	#[test]
	fn command_exposes_theme_and_width_options_and_all_contexts() {
		let cmd = command();
		assert_eq!(
			cmd.integration_types.as_deref(),
			Some(
				&[
					ApplicationIntegrationType::GuildInstall,
					ApplicationIntegrationType::UserInstall,
				][..]
			)
		);
		assert_eq!(
			cmd.contexts.as_deref(),
			Some(
				&[
					InteractionContextType::Guild,
					InteractionContextType::BotDm,
					InteractionContextType::PrivateChannel,
				][..]
			)
		);
		assert_eq!(cmd.options.len(), 2);

		let theme_opt = &cmd.options[0];
		assert_eq!(theme_opt.name, THEME_OPTION_NAME);
		assert_ne!(theme_opt.required, Some(true));
		let theme_choices: Vec<&str> = theme_opt
			.choices
			.as_deref()
			.unwrap()
			.iter()
			.map(|c| match &c.value {
				CommandOptionChoiceValue::String(v) => v.as_str(),
				_ => panic!("expected string choice"),
			})
			.collect();
		assert_eq!(theme_choices, ["dark", "white", "transparent"]);

		let width_opt = &cmd.options[1];
		assert_eq!(width_opt.name, WIDTH_OPTION_NAME);
		assert_ne!(width_opt.required, Some(true));
		let width_choices: Vec<&str> = width_opt
			.choices
			.as_deref()
			.unwrap()
			.iter()
			.map(|c| match &c.value {
				CommandOptionChoiceValue::String(v) => v.as_str(),
				_ => panic!("expected string choice"),
			})
			.collect();
		assert_eq!(width_choices, ["default", "auto"]);
	}

	#[test]
	fn custom_id_round_trip_all_combinations() {
		for theme in [Theme::Dark, Theme::White, Theme::Transparent] {
			for width in [PageWidth::Default, PageWidth::Auto] {
				let opts = RenderOptions { theme, width };
				for prefix in [MODAL_CUSTOM_ID_PREFIX, EDIT_BUTTON_ID_PREFIX] {
					let id = format_custom_id(prefix, opts);
					assert!(id.len() <= 100);
					assert_eq!(parse_custom_id(prefix, &id), Some(Ok(opts)));
				}
			}
		}
		assert_eq!(
			parse_custom_id(MODAL_CUSTOM_ID_PREFIX, "other_modal:dark:default"),
			None
		);
		assert_eq!(
			parse_custom_id(MODAL_CUSTOM_ID_PREFIX, "typst_modal:sepia:default"),
			Some(Err(()))
		);
		assert_eq!(
			parse_custom_id(EDIT_BUTTON_ID_PREFIX, "typst_edit:dark:wide"),
			Some(Err(()))
		);
		assert_eq!(
			parse_custom_id(MODAL_CUSTOM_ID_PREFIX, "typst_modal:dark:default:extra"),
			Some(Err(()))
		);
	}

	#[test]
	#[allow(deprecated)]
	fn modal_response_has_expected_fields_and_limits() {
		let opts = RenderOptions {
			theme: Theme::Transparent,
			width: PageWidth::Auto,
		};
		let resp = modal_response(opts, Some("$x^2$"));
		assert_eq!(resp.kind, InteractionResponseType::Modal);
		let data = resp.data.unwrap();
		assert_eq!(
			data.custom_id.as_deref(),
			Some("typst_modal:transparent:auto")
		);
		assert_eq!(data.title.as_deref(), Some(MODAL_TITLE));
		let components = data.components.unwrap();
		assert_eq!(components.len(), 1);
		let Component::ActionRow(row) = &components[0] else {
			panic!("expected action row");
		};
		assert_eq!(row.components.len(), 1);
		let Component::TextInput(input) = &row.components[0] else {
			panic!("expected text input");
		};
		assert_eq!(input.custom_id, CODE_INPUT_ID);
		assert_eq!(input.label.as_deref(), Some(CODE_INPUT_LABEL));
		assert_eq!(input.style, TextInputStyle::Paragraph);
		assert_eq!(input.required, Some(true));
		assert_eq!(input.min_length, Some(1));
		assert_eq!(input.max_length, Some(4000));
		assert_eq!(input.value.as_deref(), Some("$x^2$"));

		let empty = modal_response(RenderOptions::default(), None);
		let Component::ActionRow(row) = &empty.data.unwrap().components.unwrap()[0] else {
			panic!("expected action row");
		};
		let Component::TextInput(input) = &row.components[0] else {
			panic!("expected text input");
		};
		assert_eq!(input.value, None);
	}

	#[test]
	fn truncate_prefill_respects_char_boundary() {
		assert_eq!(truncate_prefill("hello"), "hello");
		let exact = "가".repeat(4000);
		assert_eq!(truncate_prefill(&exact).chars().count(), 4000);
		let over = "가".repeat(4500);
		let truncated = truncate_prefill(&over);
		assert_eq!(truncated.chars().count(), 4000);
		assert_eq!(truncated, exact);
	}
}
