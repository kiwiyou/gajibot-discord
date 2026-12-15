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
		interaction::{modal::ModalInteractionComponent, InteractionContextType, InteractionData},
	},
	channel::message::{
		component::{ButtonStyle, Checkbox, SelectMenuType, TextInput, TextInputStyle},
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
	command::CommandBuilder,
	interaction_response::{ChannelMessageBuilder, ModalBuilder},
	message::{
		ActionRowBuilder, ButtonBuilder, LabelBuilder, SelectMenuBuilder, SelectMenuOptionBuilder,
	},
};

use crate::{
	command::CommandHandler,
	config::{Config, Typst as TypstConfig},
	integration::{
		init_typst_cgroup, render_in_worker, PageWidth, RenderError, RenderOptions, RenderOutput,
		Theme,
	},
};

struct FailedAttemptEntry {
	generation: u64,
	code: String,
	options: RenderOptions,
	spoiler: bool,
}

#[derive(Default)]
struct FailedAttemptStore {
	next_generation: u64,
	entries: HashMap<Id<UserMarker>, FailedAttemptEntry>,
}

type TypstInFlight = Arc<Mutex<HashSet<Id<UserMarker>>>>;

const COMMAND_NAME: &str = "typst";
const MODAL_CUSTOM_ID: &str = "typst_modal";
const MODAL_TITLE: &str = "Typst";
const THEME_SELECT_ID: &str = "theme";
const WIDTH_SELECT_ID: &str = "width";
const SPOILER_CHECKBOX_ID: &str = "spoiler";
const CODE_INPUT_ID: &str = "code";
const CODE_INPUT_MIN_LENGTH: u16 = 1;
const CODE_INPUT_MAX_LENGTH: u16 = 4000;
const EDIT_BUTTON_ID: &str = "typst_edit";
const ATTACHMENT_NAME: &str = "typst.webp";
const SPOILER_ATTACHMENT_NAME: &str = "SPOILER_typst.webp";
const INTERNAL_ERROR_MESSAGE: &str = "Rendering failed.";
const FAST_RESPONSE_TIMEOUT: Duration = Duration::from_millis(2500);
const PERMIT_TIMEOUT: Duration = Duration::from_secs(10);
const FAILED_ATTEMPT_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Clone)]
pub(super) struct TypstState {
	cgroup_dir: Arc<PathBuf>,
	semaphore: Arc<Semaphore>,
	in_flight: TypstInFlight,
	failed_attempts: Arc<Mutex<FailedAttemptStore>>,
}

impl TypstState {
	pub(super) fn new(config: &TypstConfig) -> Self {
		Self {
			cgroup_dir: Arc::new(init_typst_cgroup()),
			semaphore: Arc::new(Semaphore::new(config.max_concurrent)),
			in_flight: Arc::new(Mutex::new(HashSet::new())),
			failed_attempts: Arc::new(Mutex::new(FailedAttemptStore::default())),
		}
	}

	fn save_failed_attempt(
		&self,
		user_id: Id<UserMarker>,
		code: String,
		options: RenderOptions,
		spoiler: bool,
	) {
		let generation = {
			let mut store = self.failed_attempts.lock().unwrap();
			store.next_generation = store.next_generation.wrapping_add(1);
			let generation = store.next_generation;
			store.entries.insert(
				user_id,
				FailedAttemptEntry {
					generation,
					code,
					options,
					spoiler,
				},
			);
			generation
		};
		let failed_attempts = self.failed_attempts.clone();
		tokio::spawn(async move {
			tokio::time::sleep(FAILED_ATTEMPT_TTL).await;
			let mut store = failed_attempts.lock().unwrap();
			if store
				.entries
				.get(&user_id)
				.is_some_and(|entry| entry.generation == generation)
			{
				store.entries.remove(&user_id);
			}
		});
	}

	fn clear_failed_attempt(&self, user_id: Id<UserMarker>) {
		self.failed_attempts
			.lock()
			.unwrap()
			.entries
			.remove(&user_id);
	}

	fn get_failed_attempt(&self, user_id: Id<UserMarker>) -> Option<(String, RenderOptions, bool)> {
		self.failed_attempts
			.lock()
			.unwrap()
			.entries
			.get(&user_id)
			.map(|entry| (entry.code.clone(), entry.options, entry.spoiler))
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

#[derive(Debug, PartialEq, Eq)]
struct ModalSubmission {
	code: String,
	options: RenderOptions,
	spoiler: bool,
}

enum TypstAction {
	OpenModal,
	SubmitModal(Result<ModalSubmission, String>),
	Edit,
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

impl CommandHandler {
	pub(super) fn extract_typst(
		&self,
		application_id: Id<ApplicationMarker>,
		event: &InteractionCreate,
	) -> Option<TypstCommand> {
		let action = match event.data.as_ref()? {
			InteractionData::ApplicationCommand(data) if data.name == COMMAND_NAME => {
				TypstAction::OpenModal
			}
			InteractionData::ModalSubmit(data) if data.custom_id == MODAL_CUSTOM_ID => {
				TypstAction::SubmitModal(extract_modal_submission(&data.components))
			}
			InteractionData::MessageComponent(data) if data.custom_id == EDIT_BUTTON_ID => {
				TypstAction::Edit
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

fn extract_modal_submission(
	components: &[ModalInteractionComponent],
) -> Result<ModalSubmission, String> {
	let mut theme = None;
	let mut width = None;
	let mut spoiler = false;
	let mut code = None;

	for component in components {
		let ModalInteractionComponent::Label(label) = component else {
			continue;
		};
		match label.component.as_ref() {
			ModalInteractionComponent::StringSelect(select)
				if select.custom_id == THEME_SELECT_ID =>
			{
				let [val] = select.values.as_slice() else {
					return Err(format!(
						"expected 1 theme value, got {}",
						select.values.len()
					));
				};
				theme = Some(
					val.parse::<Theme>()
						.map_err(|()| format!("unknown theme value: {val}"))?,
				);
			}
			ModalInteractionComponent::StringSelect(select)
				if select.custom_id == WIDTH_SELECT_ID =>
			{
				let [val] = select.values.as_slice() else {
					return Err(format!(
						"expected 1 width value, got {}",
						select.values.len()
					));
				};
				width = Some(
					val.parse::<PageWidth>()
						.map_err(|()| format!("unknown width value: {val}"))?,
				);
			}
			ModalInteractionComponent::Checkbox(checkbox)
				if checkbox.custom_id == SPOILER_CHECKBOX_ID =>
			{
				spoiler = checkbox.value;
			}
			ModalInteractionComponent::TextInput(input) if input.custom_id == CODE_INPUT_ID => {
				code = Some(input.value.clone());
			}
			_ => {}
		}
	}

	let theme = theme.ok_or_else(|| "missing theme value in modal submit".to_owned())?;
	let width = width.ok_or_else(|| "missing width value in modal submit".to_owned())?;
	let code = code.ok_or_else(|| "missing code value in modal submit".to_owned())?;
	Ok(ModalSubmission {
		code,
		options: RenderOptions { theme, width },
		spoiler,
	})
}

#[allow(deprecated)]
fn modal_response(
	options: RenderOptions,
	spoiler: bool,
	prefill: Option<&str>,
) -> InteractionResponse {
	let theme_select = SelectMenuBuilder::new(THEME_SELECT_ID, SelectMenuType::Text)
		.min_values(1)
		.max_values(1)
		.required(true)
		.option(
			SelectMenuOptionBuilder::new("Dark", Theme::Dark.as_str())
				.default(options.theme == Theme::Dark),
		)
		.option(
			SelectMenuOptionBuilder::new("White", Theme::White.as_str())
				.default(options.theme == Theme::White),
		)
		.option(
			SelectMenuOptionBuilder::new("Transparent", Theme::Transparent.as_str())
				.default(options.theme == Theme::Transparent),
		)
		.build();

	let width_select = SelectMenuBuilder::new(WIDTH_SELECT_ID, SelectMenuType::Text)
		.min_values(1)
		.max_values(1)
		.required(true)
		.option(
			SelectMenuOptionBuilder::new("Default (300pt)", PageWidth::Default.as_str())
				.default(options.width == PageWidth::Default),
		)
		.option(
			SelectMenuOptionBuilder::new("Auto (fit content)", PageWidth::Auto.as_str())
				.default(options.width == PageWidth::Auto),
		)
		.build();

	let spoiler_checkbox = Component::Checkbox(Checkbox {
		custom_id: SPOILER_CHECKBOX_ID.to_owned(),
		default: Some(spoiler),
		id: None,
	});

	let value = prefill.filter(|s| !s.is_empty()).map(truncate_prefill);
	let code_input = Component::TextInput(TextInput {
		custom_id: CODE_INPUT_ID.to_owned(),
		id: None,
		label: None,
		max_length: Some(CODE_INPUT_MAX_LENGTH),
		min_length: Some(CODE_INPUT_MIN_LENGTH),
		placeholder: None,
		required: Some(true),
		style: TextInputStyle::Paragraph,
		value,
	});

	let theme_label = LabelBuilder::new("Theme", Component::SelectMenu(theme_select)).build();
	let width_label = LabelBuilder::new("Width", Component::SelectMenu(width_select)).build();
	let spoiler_label = LabelBuilder::new("Spoiler", spoiler_checkbox).build();
	let code_label = LabelBuilder::new("Typst code", code_input).build();

	ModalBuilder::new(
		MODAL_CUSTOM_ID,
		MODAL_TITLE,
		[theme_label, width_label, spoiler_label, code_label],
	)
	.build()
}

fn truncate_prefill(text: &str) -> String {
	let max = usize::from(CODE_INPUT_MAX_LENGTH);
	match text.char_indices().nth(max) {
		Some((byte_idx, _)) => text[..byte_idx].to_owned(),
		None => text.to_owned(),
	}
}

fn edit_button_row() -> Component {
	Component::ActionRow(
		ActionRowBuilder::new()
			.component(
				ButtonBuilder::new(ButtonStyle::Secondary)
					.label("Edit")
					.custom_id(EDIT_BUTTON_ID)
					.build(),
			)
			.build(),
	)
}

const fn attachment_name(spoiler: bool) -> &'static str {
	if spoiler {
		SPOILER_ATTACHMENT_NAME
	} else {
		ATTACHMENT_NAME
	}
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
			TypstAction::OpenModal => {
				self.open_modal(&interaction, RenderOptions::default(), false, None)
					.await;
			}
			TypstAction::SubmitModal(ref submission) => {
				self.submit_modal(&interaction, submission).await;
			}
			TypstAction::Edit => {
				let (prefill, options, spoiler) = match self
					.user_id
					.and_then(|user_id| self.state.get_failed_attempt(user_id))
				{
					Some((code, options, spoiler)) => (Some(code), options, spoiler),
					None => (None, RenderOptions::default(), false),
				};
				self.open_modal(&interaction, options, spoiler, prefill.as_deref())
					.await;
			}
		}
	}

	async fn open_modal(
		&self,
		interaction: &InteractionClient<'_>,
		options: RenderOptions,
		spoiler: bool,
		prefill: Option<&str>,
	) {
		let modal = modal_response(options, spoiler, prefill);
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
		submission: &Result<ModalSubmission, String>,
	) {
		info!("rendering typst");

		let submission = match submission {
			Ok(submission) => submission,
			Err(err) => {
				error!(error = %err, "invalid typst modal submission");
				self.respond_ephemeral_error(interaction, INTERNAL_ERROR_MESSAGE, false)
					.await;
				return;
			}
		};
		let code = submission.code.as_str();
		let options = submission.options;
		let spoiler = submission.spoiler;

		let Some(user_id) = self.user_id else {
			error!("typst interaction missing invoking user id");
			self.respond_ephemeral_error(interaction, INTERNAL_ERROR_MESSAGE, false)
				.await;
			return;
		};
		let Some(_in_flight_guard) = InFlightGuard::acquire(&self.state.in_flight, user_id) else {
			let msg = "You already have a render in progress";
			warn!(error = msg, "typst render user error");
			self.respond_ephemeral_error(interaction, msg, false).await;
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
				self.state.clear_failed_attempt(user_id);
				let mut builder = ChannelMessageBuilder::new()
					.allowed_mentions(AllowedMentions::default())
					.attachments([Attachment::from_bytes(
						attachment_name(spoiler).to_owned(),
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
				self.state
					.save_failed_attempt(user_id, code.to_owned(), options, spoiler);
				let msg = log_and_message(err);
				self.respond_ephemeral_error(interaction, &msg, true).await;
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
						self.state.clear_failed_attempt(user_id);
						let no_mentions = AllowedMentions::default();
						let notice = page_notice(&output);
						let attachments = [Attachment::from_bytes(
							attachment_name(spoiler).to_owned(),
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
							self.state.save_failed_attempt(
								user_id,
								code.to_owned(),
								options,
								spoiler,
							);
							self.delete_and_followup_error(interaction, INTERNAL_ERROR_MESSAGE)
								.await;
						}
					}
					Err(err) => {
						self.state
							.save_failed_attempt(user_id, code.to_owned(), options, spoiler);
						let msg = log_and_message(err);
						self.delete_and_followup_error(interaction, &msg).await;
					}
				}
			}
		}
	}

	async fn respond_ephemeral_error(
		&self,
		interaction: &InteractionClient<'_>,
		message: &str,
		with_edit: bool,
	) {
		let mut builder = ChannelMessageBuilder::new()
			.allowed_mentions(AllowedMentions::default())
			.content(message)
			.flags(MessageFlags::EPHEMERAL);
		if with_edit {
			builder = builder.components([edit_button_row()]);
		}
		let response = builder.build();
		if let Err(err) = interaction
			.create_response(self.interaction_id, &self.token, &response)
			.await
		{
			error!(error = ?err, "failed to send typst error response");
		}
	}

	async fn delete_and_followup_error(&self, interaction: &InteractionClient<'_>, message: &str) {
		if let Err(err) = interaction.delete_response(&self.token).await {
			error!(error = ?err, "failed to delete deferred typst response");
		}
		let no_mentions = AllowedMentions::default();
		let components = [edit_button_row()];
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
	use twilight_model::application::interaction::modal::{
		ModalInteractionCheckbox, ModalInteractionData, ModalInteractionLabel,
		ModalInteractionStringSelect, ModalInteractionTextInput,
	};

	use super::*;

	#[test]
	fn command_has_no_options_and_supports_all_contexts() {
		let cmd = command();
		assert!(cmd.options.is_empty());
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
	}

	#[test]
	fn modal_json_has_four_labels_with_expected_fields_defaults_and_limits() {
		let opts = RenderOptions {
			theme: Theme::Transparent,
			width: PageWidth::Auto,
		};
		let resp = modal_response(opts, true, Some("$x^2$"));
		let json = serde_json::to_value(&resp).unwrap();
		assert_eq!(json["type"], 9);
		assert_eq!(json["data"]["custom_id"], MODAL_CUSTOM_ID);
		assert_eq!(json["data"]["title"], MODAL_TITLE);

		let components = json["data"]["components"].as_array().unwrap();
		assert_eq!(components.len(), 4);

		// Label 1: Theme
		assert_eq!(components[0]["type"], 18);
		assert_eq!(components[0]["label"], "Theme");
		let theme = &components[0]["component"];
		assert_eq!(theme["type"], 3);
		assert_eq!(theme["custom_id"], THEME_SELECT_ID);
		assert_eq!(theme["min_values"], 1);
		assert_eq!(theme["max_values"], 1);
		let theme_opts = theme["options"].as_array().unwrap();
		assert_eq!(theme_opts.len(), 3);
		assert_eq!(theme_opts[0]["label"], "Dark");
		assert_eq!(theme_opts[0]["value"], "dark");
		assert_eq!(theme_opts[0]["default"], false);
		assert_eq!(theme_opts[1]["label"], "White");
		assert_eq!(theme_opts[1]["value"], "white");
		assert_eq!(theme_opts[1]["default"], false);
		assert_eq!(theme_opts[2]["label"], "Transparent");
		assert_eq!(theme_opts[2]["value"], "transparent");
		assert_eq!(theme_opts[2]["default"], true);

		// Label 2: Width
		assert_eq!(components[1]["type"], 18);
		assert_eq!(components[1]["label"], "Width");
		let width = &components[1]["component"];
		assert_eq!(width["type"], 3);
		assert_eq!(width["custom_id"], WIDTH_SELECT_ID);
		assert_eq!(width["min_values"], 1);
		assert_eq!(width["max_values"], 1);
		let width_opts = width["options"].as_array().unwrap();
		assert_eq!(width_opts.len(), 2);
		assert_eq!(width_opts[0]["label"], "Default (300pt)");
		assert_eq!(width_opts[0]["value"], "default");
		assert_eq!(width_opts[0]["default"], false);
		assert_eq!(width_opts[1]["label"], "Auto (fit content)");
		assert_eq!(width_opts[1]["value"], "auto");
		assert_eq!(width_opts[1]["default"], true);

		// Label 3: Spoiler
		assert_eq!(components[2]["type"], 18);
		assert_eq!(components[2]["label"], "Spoiler");
		let spoiler = &components[2]["component"];
		assert_eq!(spoiler["type"], 23);
		assert_eq!(spoiler["custom_id"], SPOILER_CHECKBOX_ID);
		assert_eq!(spoiler["default"], true);

		// Label 4: Typst code
		assert_eq!(components[3]["type"], 18);
		assert_eq!(components[3]["label"], "Typst code");
		let code = &components[3]["component"];
		assert_eq!(code["type"], 4);
		assert_eq!(code["custom_id"], CODE_INPUT_ID);
		assert_eq!(code["style"], 2);
		assert_eq!(code["required"], true);
		assert_eq!(code["min_length"], 1);
		assert_eq!(code["max_length"], 4000);
		assert_eq!(code["value"], "$x^2$");
		assert!(code.get("label").is_none());

		let resp_no_spoiler = modal_response(opts, false, None);
		let json_no_spoiler = serde_json::to_value(&resp_no_spoiler).unwrap();
		assert_eq!(
			json_no_spoiler["data"]["components"][2]["component"]["default"],
			false
		);
		assert_eq!(attachment_name(false), "typst.webp");
		assert_eq!(attachment_name(true), "SPOILER_typst.webp");
	}

	#[test]
	fn extract_modal_submission_reads_values_and_rejects_invalid() {
		let data = ModalInteractionData {
			custom_id: MODAL_CUSTOM_ID.to_owned(),
			resolved: None,
			components: vec![
				ModalInteractionComponent::Label(ModalInteractionLabel {
					id: 1,
					component: Box::new(ModalInteractionComponent::StringSelect(
						ModalInteractionStringSelect {
							id: 2,
							custom_id: THEME_SELECT_ID.to_owned(),
							values: vec!["white".to_owned()],
						},
					)),
				}),
				ModalInteractionComponent::Label(ModalInteractionLabel {
					id: 3,
					component: Box::new(ModalInteractionComponent::StringSelect(
						ModalInteractionStringSelect {
							id: 4,
							custom_id: WIDTH_SELECT_ID.to_owned(),
							values: vec!["auto".to_owned()],
						},
					)),
				}),
				ModalInteractionComponent::Label(ModalInteractionLabel {
					id: 5,
					component: Box::new(ModalInteractionComponent::Checkbox(
						ModalInteractionCheckbox {
							id: 6,
							custom_id: SPOILER_CHECKBOX_ID.to_owned(),
							value: true,
						},
					)),
				}),
				ModalInteractionComponent::Label(ModalInteractionLabel {
					id: 7,
					component: Box::new(ModalInteractionComponent::TextInput(
						ModalInteractionTextInput {
							id: 8,
							custom_id: CODE_INPUT_ID.to_owned(),
							value: "$x^2$".to_owned(),
						},
					)),
				}),
			],
		};
		assert_eq!(
			extract_modal_submission(&data.components),
			Ok(ModalSubmission {
				code: "$x^2$".to_owned(),
				options: RenderOptions {
					theme: Theme::White,
					width: PageWidth::Auto,
				},
				spoiler: true,
			})
		);

		// Unchecked spoiler produces spoiler: false.
		let mut unchecked_spoiler = data.clone();
		unchecked_spoiler.components[2] = ModalInteractionComponent::Label(ModalInteractionLabel {
			id: 5,
			component: Box::new(ModalInteractionComponent::Checkbox(
				ModalInteractionCheckbox {
					id: 6,
					custom_id: SPOILER_CHECKBOX_ID.to_owned(),
					value: false,
				},
			)),
		});
		assert_eq!(
			extract_modal_submission(&unchecked_spoiler.components),
			Ok(ModalSubmission {
				code: "$x^2$".to_owned(),
				options: RenderOptions {
					theme: Theme::White,
					width: PageWidth::Auto,
				},
				spoiler: false,
			})
		);

		// Missing spoiler checkbox defaults to false.
		let mut missing_spoiler = data.clone();
		missing_spoiler.components.remove(2);
		assert_eq!(
			extract_modal_submission(&missing_spoiler.components),
			Ok(ModalSubmission {
				code: "$x^2$".to_owned(),
				options: RenderOptions {
					theme: Theme::White,
					width: PageWidth::Auto,
				},
				spoiler: false,
			})
		);

		// Unknown theme value is rejected.
		let mut bad_theme = data.clone();
		bad_theme.components[0] = ModalInteractionComponent::Label(ModalInteractionLabel {
			id: 1,
			component: Box::new(ModalInteractionComponent::StringSelect(
				ModalInteractionStringSelect {
					id: 2,
					custom_id: THEME_SELECT_ID.to_owned(),
					values: vec!["sepia".to_owned()],
				},
			)),
		});
		assert!(extract_modal_submission(&bad_theme.components).is_err());

		// Missing width component is rejected.
		let mut missing_width = data;
		missing_width.components.remove(1);
		assert!(extract_modal_submission(&missing_width.components).is_err());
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
