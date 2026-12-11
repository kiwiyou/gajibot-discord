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
			application_command::CommandOptionValue, InteractionContextType, InteractionData,
		},
	},
	channel::message::{component::ButtonStyle, AllowedMentions, Component, MessageFlags},
	gateway::payload::incoming::InteractionCreate,
	http::{
		attachment::Attachment,
		interaction::{InteractionResponse, InteractionResponseData, InteractionResponseType},
	},
	id::{
		marker::{ApplicationMarker, InteractionMarker, MessageMarker, UserMarker},
		Id,
	},
	oauth::ApplicationIntegrationType,
};
use twilight_util::builder::{
	command::{CommandBuilder, StringBuilder},
	interaction_response::ChannelMessageBuilder,
	message::{ActionRowBuilder, ButtonBuilder},
};

use crate::{
	command::CommandHandler,
	config::{Config, Typst as TypstConfig},
	integration::{init_typst_cgroup, render_in_worker, RenderError},
};

struct PreviewEntry {
	user_id: Id<UserMarker>,
	bytes: Vec<u8>,
}

type TypstPreviews = Arc<Mutex<HashMap<Id<MessageMarker>, PreviewEntry>>>;
type TypstInFlight = Arc<Mutex<HashSet<Id<UserMarker>>>>;

const COMMAND_NAME: &str = "typst";
const CODE_OPTION_NAME: &str = "code";
const POST_BUTTON_ID: &str = "typst_post";
const CANCEL_BUTTON_ID: &str = "typst_cancel";
const ATTACHMENT_NAME: &str = "typst.webp";
const INTERNAL_ERROR_MESSAGE: &str = "Rendering failed.";
const PERMIT_TIMEOUT: Duration = Duration::from_secs(10);
const PREVIEW_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Clone)]
pub(super) struct TypstState {
	cgroup_dir: Arc<PathBuf>,
	semaphore: Arc<Semaphore>,
	in_flight: TypstInFlight,
	previews: TypstPreviews,
}

impl TypstState {
	pub(super) fn new(config: &TypstConfig) -> Self {
		Self {
			cgroup_dir: Arc::new(init_typst_cgroup()),
			semaphore: Arc::new(Semaphore::new(config.max_concurrent)),
			in_flight: Arc::new(Mutex::new(HashSet::new())),
			previews: Arc::new(Mutex::new(HashMap::new())),
		}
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
		.option(StringBuilder::new(CODE_OPTION_NAME, "Typst source").required(true))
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
	Render {
		code: String,
	},
	Post {
		message_id: Option<Id<MessageMarker>>,
	},
	Cancel {
		message_id: Option<Id<MessageMarker>>,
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

impl CommandHandler {
	pub(super) fn extract_typst(
		&self,
		application_id: Id<ApplicationMarker>,
		event: &InteractionCreate,
	) -> Option<TypstCommand> {
		let action = match event.data.as_ref()? {
			InteractionData::ApplicationCommand(data) if data.name == COMMAND_NAME => {
				let code = data.options.iter().find_map(|opt| {
					if opt.name != CODE_OPTION_NAME {
						return None;
					}
					match &opt.value {
						CommandOptionValue::String(code) => Some(code.clone()),
						_ => None,
					}
				})?;
				TypstAction::Render { code }
			}
			InteractionData::MessageComponent(data) if data.custom_id == POST_BUTTON_ID => {
				TypstAction::Post {
					message_id: event.message.as_ref().map(|m| m.id),
				}
			}
			InteractionData::MessageComponent(data) if data.custom_id == CANCEL_BUTTON_ID => {
				TypstAction::Cancel {
					message_id: event.message.as_ref().map(|m| m.id),
				}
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

impl TypstCommand {
	#[tracing::instrument(skip(self))]
	pub(super) async fn handle(self) {
		let client = self.client.clone();
		let interaction = client.interaction(self.application_id);
		match self.action {
			TypstAction::Render { ref code } => self.render(&interaction, code).await,
			TypstAction::Post { message_id } => self.post(&interaction, message_id).await,
			TypstAction::Cancel { message_id } => self.cancel(&interaction, message_id).await,
		}
	}

	async fn render(&self, interaction: &InteractionClient<'_>, code: &str) {
		info!("rendering typst");
		let defer = InteractionResponse {
			kind: InteractionResponseType::DeferredChannelMessageWithSource,
			data: Some(InteractionResponseData {
				flags: Some(MessageFlags::EPHEMERAL),
				..Default::default()
			}),
		};
		if let Err(err) = interaction
			.create_response(self.interaction_id, &self.token, &defer)
			.await
		{
			error!(error = ?err, "failed to defer typst interaction");
			return;
		}

		let Some(user_id) = self.user_id else {
			error!("typst interaction missing invoking user id");
			self.send_error_reply(interaction, INTERNAL_ERROR_MESSAGE)
				.await;
			return;
		};
		let Some(_in_flight_guard) = InFlightGuard::acquire(&self.state.in_flight, user_id) else {
			let msg = "You already have a render in progress";
			warn!(error = msg, "typst render user error");
			self.send_error_reply(interaction, msg).await;
			return;
		};

		let Ok(permit_result) =
			tokio::time::timeout(PERMIT_TIMEOUT, self.state.semaphore.clone().acquire_owned())
				.await
		else {
			let msg = "Renderer is busy, try again shortly";
			warn!(error = msg, "typst render user error");
			self.send_error_reply(interaction, msg).await;
			return;
		};
		let Ok(_permit) = permit_result else {
			error!("typst render semaphore closed");
			self.send_error_reply(interaction, INTERNAL_ERROR_MESSAGE)
				.await;
			return;
		};

		let render_id = format!("{}-{}", user_id.get(), self.interaction_id.get());
		let output =
			match render_in_worker(&self.config.typst, &self.state.cgroup_dir, &render_id, code)
				.await
			{
				Ok(output) => output,
				Err(RenderError::User(msg)) => {
					warn!(error = %msg, "typst render user error");
					self.send_error_reply(interaction, &msg).await;
					return;
				}
				Err(RenderError::Internal(err)) => {
					error!(error = %err, "typst render internal error");
					self.send_error_reply(interaction, INTERNAL_ERROR_MESSAGE)
						.await;
					return;
				}
			};

		let no_mentions = AllowedMentions::default();
		let attachments = [Attachment::from_bytes(
			ATTACHMENT_NAME.to_owned(),
			output.webp.clone(),
			1,
		)];
		let components = [Component::ActionRow(
			ActionRowBuilder::new()
				.component(
					ButtonBuilder::new(ButtonStyle::Success)
						.label("Post")
						.custom_id(POST_BUTTON_ID)
						.build(),
				)
				.component(
					ButtonBuilder::new(ButtonStyle::Secondary)
						.label("Cancel")
						.custom_id(CANCEL_BUTTON_ID)
						.build(),
				)
				.build(),
		)];
		let page_notice = (output.page_count > 1)
			.then(|| format!("Only the first page is shown ({} pages)", output.page_count));
		let mut req = interaction
			.update_response(&self.token)
			.allowed_mentions(Some(&no_mentions))
			.attachments(&attachments)
			.components(Some(&components));
		if let Some(notice) = page_notice.as_deref() {
			req = req.content(Some(notice));
		}
		let response = match req.await {
			Ok(resp) => resp,
			Err(err) => {
				error!(error = ?err, "failed to update typst preview");
				self.send_error_reply(interaction, INTERNAL_ERROR_MESSAGE)
					.await;
				return;
			}
		};
		let message = match response.model().await {
			Ok(msg) => msg,
			Err(err) => {
				error!(error = ?err, "failed to decode typst preview message");
				self.send_error_reply(interaction, INTERNAL_ERROR_MESSAGE)
					.await;
				return;
			}
		};
		{
			let mut previews = self.state.previews.lock().unwrap();
			previews.retain(|_, entry| entry.user_id != user_id);
			previews.insert(
				message.id,
				PreviewEntry {
					user_id,
					bytes: output.webp,
				},
			);
		}
		let previews = self.state.previews.clone();
		let message_id = message.id;
		tokio::spawn(async move {
			tokio::time::sleep(PREVIEW_TTL).await;
			previews.lock().unwrap().remove(&message_id);
		});
	}

	async fn post(
		&self,
		interaction: &InteractionClient<'_>,
		message_id: Option<Id<MessageMarker>>,
	) {
		let bytes = message_id.and_then(|id| {
			self.state
				.previews
				.lock()
				.unwrap()
				.get(&id)
				.map(|entry| entry.bytes.clone())
		});
		let Some(bytes) = bytes else {
			let expired = ChannelMessageBuilder::new()
				.allowed_mentions(AllowedMentions::default())
				.content("Preview expired")
				.flags(MessageFlags::EPHEMERAL)
				.build();
			if let Err(err) = interaction
				.create_response(self.interaction_id, &self.token, &expired)
				.await
			{
				error!(error = ?err, "failed to respond preview expired");
			}
			return;
		};

		let defer = InteractionResponse {
			kind: InteractionResponseType::DeferredUpdateMessage,
			data: None,
		};
		if let Err(err) = interaction
			.create_response(self.interaction_id, &self.token, &defer)
			.await
		{
			error!(error = ?err, "failed to defer typst post");
			return;
		}

		let no_mentions = AllowedMentions::default();
		let attachment = Attachment::from_bytes(ATTACHMENT_NAME.to_owned(), bytes, 1);
		if let Err(err) = interaction
			.create_followup(&self.token)
			.allowed_mentions(Some(&no_mentions))
			.attachments(&[attachment])
			.await
		{
			error!(error = ?err, "failed to post typst image");
			if let Err(err) = interaction
				.update_response(&self.token)
				.allowed_mentions(Some(&no_mentions))
				.content(Some("Posting failed."))
				.await
			{
				error!(error = ?err, "failed to notify post failure");
			}
			return;
		}

		if let Some(id) = message_id {
			self.state.previews.lock().unwrap().remove(&id);
		}

		if let Err(err) = interaction.delete_response(&self.token).await {
			error!(error = ?err, "failed to delete typst preview");
		}
	}

	async fn cancel(
		&self,
		interaction: &InteractionClient<'_>,
		message_id: Option<Id<MessageMarker>>,
	) {
		if let Some(id) = message_id {
			self.state.previews.lock().unwrap().remove(&id);
		}
		let defer = InteractionResponse {
			kind: InteractionResponseType::DeferredUpdateMessage,
			data: None,
		};
		if let Err(err) = interaction
			.create_response(self.interaction_id, &self.token, &defer)
			.await
		{
			error!(error = ?err, "failed to defer typst cancel");
			return;
		}
		if let Err(err) = interaction.delete_response(&self.token).await {
			error!(error = ?err, "failed to delete typst preview");
		}
	}

	async fn send_error_reply(&self, interaction: &InteractionClient<'_>, message: &str) {
		let no_mentions = AllowedMentions::default();
		if let Err(err) = interaction
			.update_response(&self.token)
			.allowed_mentions(Some(&no_mentions))
			.content(Some(message))
			.components(Some(&[]))
			.await
		{
			error!(error = ?err, "failed to send typst error response");
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn command_supports_user_and_guild_installs_in_all_contexts() {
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
	}
}
