use std::fmt::Write;
use std::sync::Arc;

use tracing::{error, info};
use twilight_http::Client;
use twilight_model::{
	application::{
		command::{Command, CommandType},
		interaction::{
			application_command::CommandOptionValue, InteractionContextType, InteractionData,
		},
	},
	channel::message::{embed::EmbedFooter, AllowedMentions, Embed, MessageFlags},
	gateway::payload::incoming::{InteractionCreate, MessageCreate},
	id::{
		marker::{ApplicationMarker, ChannelMarker, InteractionMarker, MessageMarker},
		Id,
	},
	oauth::ApplicationIntegrationType,
};
use twilight_util::builder::{
	command::{CommandBuilder, StringBuilder},
	interaction_response::ChannelMessageBuilder,
};

use crate::{
	command::CommandHandler,
	config::Config,
	integration::{DaumClient, GeneralSearch, GeneralSearchHit},
};

const COMMAND_NAME: &str = "daum";
const QUERY_OPTION_NAME: &str = "query";

pub(super) fn command() -> Command {
	CommandBuilder::new(
		COMMAND_NAME,
		"Search Daum dictionary",
		CommandType::ChatInput,
	)
	.option(
		StringBuilder::new(QUERY_OPTION_NAME, "Word or phrase to search")
			.required(true)
			.build(),
	)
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

enum DaumTarget {
	Message {
		channel_id: Id<ChannelMarker>,
		message_id: Id<MessageMarker>,
	},
	Interaction {
		application_id: Id<ApplicationMarker>,
		interaction_id: Id<InteractionMarker>,
		token: String,
	},
}

enum PendingReply {
	Message {
		channel_id: Id<ChannelMarker>,
		message_id: Id<MessageMarker>,
	},
	Interaction {
		application_id: Id<ApplicationMarker>,
		token: String,
	},
}

pub struct DaumCommand {
	query: String,
	target: DaumTarget,
	config: Arc<Config>,
	client: Arc<Client>,
	daum: Arc<DaumClient>,
}

impl CommandHandler {
	pub fn extract_daum(&self, event: &MessageCreate) -> Option<DaumCommand> {
		let text = &event.content;
		text.strip_prefix("d ")
			.or_else(|| text.strip_prefix("D "))
			.map(|query| DaumCommand {
				query: query.to_owned(),
				target: DaumTarget::Message {
					channel_id: event.channel_id,
					message_id: event.id,
				},
				config: self.config.clone(),
				client: self.client.clone(),
				daum: self.daum_client.clone(),
			})
	}

	pub(super) fn extract_daum_interaction(
		&self,
		application_id: Id<ApplicationMarker>,
		event: &InteractionCreate,
	) -> Option<DaumCommand> {
		let InteractionData::ApplicationCommand(data) = event.data.as_ref()? else {
			return None;
		};
		if data.name != COMMAND_NAME {
			return None;
		}
		let query = data.options.iter().find_map(|option| {
			if option.name != QUERY_OPTION_NAME {
				return None;
			}
			match &option.value {
				CommandOptionValue::String(value) => {
					let trimmed = value.trim();
					(!trimmed.is_empty()).then(|| trimmed.to_owned())
				}
				_ => None,
			}
		})?;

		Some(DaumCommand {
			query,
			target: DaumTarget::Interaction {
				application_id,
				interaction_id: event.id,
				token: event.token.clone(),
			},
			config: self.config.clone(),
			client: self.client.clone(),
			daum: self.daum_client.clone(),
		})
	}
}

impl DaumCommand {
	#[tracing::instrument(skip(self))]
	pub async fn handle(self) {
		info!(query = self.query, "query daum");
		let Self {
			query,
			target,
			config,
			client,
			daum,
		} = self;
		let loading_text = format!(
			"{query} {loading}",
			loading = config
				.daum
				.loading_emoji
				.as_deref()
				.unwrap_or("Searching..."),
		);

		let pending = match target {
			DaumTarget::Message {
				channel_id,
				message_id,
			} => {
				let reply = client
					.create_message(channel_id)
					.reply(message_id)
					.flags(MessageFlags::SUPPRESS_NOTIFICATIONS)
					.content(&loading_text)
					.await
					.unwrap()
					.model()
					.await
					.unwrap();
				PendingReply::Message {
					channel_id: reply.channel_id,
					message_id: reply.id,
				}
			}
			DaumTarget::Interaction {
				application_id,
				interaction_id,
				token,
			} => {
				let response = ChannelMessageBuilder::new()
					.allowed_mentions(AllowedMentions::default())
					.content(loading_text)
					.build();
				if let Err(err) = client
					.interaction(application_id)
					.create_response(interaction_id, &token, &response)
					.await
				{
					error!(error = ?err, "failed to respond to daum interaction");
					return;
				}
				PendingReply::Interaction {
					application_id,
					token,
				}
			}
		};

		let result = daum.search_general(&query).await.map(|search| {
			info!(?search, "daum search succeeded");
			build_embed(search, &config)
		});
		let idk = config.daum.idk_emoji.as_deref().unwrap_or("No result");

		match pending {
			PendingReply::Message {
				channel_id,
				message_id,
			} => {
				let edit = client.update_message(channel_id, message_id);
				match result {
					None => {
						edit.content(Some(idk)).await.unwrap();
					}
					Some(embed) => {
						edit.content(None).embeds(Some(&[embed])).await.unwrap();
					}
				}
			}
			PendingReply::Interaction {
				application_id,
				token,
			} => {
				let interaction = client.interaction(application_id);
				let res = match result {
					None => interaction.update_response(&token).content(Some(idk)).await,
					Some(embed) => {
						let embeds = [embed];
						interaction
							.update_response(&token)
							.content(None)
							.embeds(Some(&embeds))
							.await
					}
				};
				if let Err(err) = res {
					error!(error = ?err, "failed to update daum interaction response");
				}
			}
		}
	}
}

fn build_embed(search: GeneralSearch, config: &Config) -> Embed {
	let mut embed = Embed {
		author: None,
		color: Some(0x0090ff),
		description: None,
		fields: vec![],
		flags: None,
		footer: None,
		image: None,
		kind: "rich".into(),
		provider: None,
		thumbnail: None,
		timestamp: None,
		title: None,
		url: None,
		video: None,
	};
	match search.hit {
		GeneralSearchHit::En {
			lemma,
			definitions,
			phonetics,
		} => {
			let mut content = String::new();
			if let Some((ame, bre)) = phonetics {
				content.push_str("-# ");
				if ame == bre {
					content.push_str(&bre);
				} else {
					write!(&mut content, "美 {ame} 英 {bre}").unwrap();
				}
				content.push('\n');
			}
			if let Some((first, defs)) = definitions.split_first() {
				if defs.is_empty() {
					content.push_str(first);
				} else {
					write!(&mut content, r"1\. {first}").unwrap();
					for (i, def) in defs.iter().enumerate() {
						write!(&mut content, " {num}. {def}", num = i + 2).unwrap();
					}
				}
			}
			embed.title = Some(lemma);
			embed.description = Some(content);
		}
		GeneralSearchHit::Ko {
			lemma,
			definitions,
			foreign,
			phonetics,
		} => {
			let mut title = String::new();
			title.push_str(&lemma);
			if let Some(foreign) = foreign {
				write!(&mut title, " `{foreign}`").unwrap();
			}
			let mut description = String::new();
			if let Some(phonetics) = phonetics {
				writeln!(&mut description, "-# {phonetics}").unwrap();
			}
			if let Some((first, defs)) = definitions.split_first() {
				if defs.is_empty() {
					description.push_str(first);
				} else {
					write!(&mut description, "1. {first}").unwrap();
					for (i, def) in defs.iter().enumerate() {
						write!(&mut description, "\n{num}. {def}", num = i + 2).unwrap();
					}
				}
			}
			embed.title = Some(title);
			embed.description = Some(description);
		}
		GeneralSearchHit::Ja {
			lemma,
			definitions,
			kanji,
			phonetics,
		} => {
			let mut title = String::new();
			title.push_str(&lemma);
			if let Some(foreign) = kanji {
				write!(&mut title, " `{foreign}`").unwrap();
			}
			let mut description = String::new();
			if let Some(phonetics) = phonetics {
				writeln!(&mut description, "-# {phonetics}").unwrap();
			}
			if let Some((first, defs)) = definitions.split_first() {
				if defs.is_empty() {
					description.push_str(first);
				} else {
					write!(&mut description, r"1\. {first}").unwrap();
					for (i, def) in defs.iter().enumerate() {
						write!(&mut description, " {num}. {def}", num = i + 2).unwrap();
					}
				}
			}
			embed.title = Some(title);
			embed.description = Some(description);
		}
		GeneralSearchHit::Zh {
			lemma,
			definitions,
			phonetics,
		} => {
			let mut description = String::new();
			if let Some(phonetics) = phonetics {
				writeln!(&mut description, "-# {phonetics}").unwrap();
			}
			if let Some((first, defs)) = definitions.split_first() {
				if defs.is_empty() {
					description.push_str(first);
				} else {
					write!(&mut description, r"1\. {first}").unwrap();
					for (i, def) in defs.iter().enumerate() {
						write!(&mut description, " {num}. {def}", num = i + 2).unwrap();
					}
				}
			}
			embed.title = Some(lemma);
			embed.description = Some(description);
		}
	}
	if !search.typo.is_empty() {
		embed.footer = Some(EmbedFooter {
			icon_url: config.daum.maybe_url.clone(),
			proxy_icon_url: None,
			text: search.typo.join(", "),
		});
	}
	embed
}

#[cfg(test)]
mod tests {
	use twilight_model::application::command::CommandOptionType;

	use super::*;

	#[test]
	fn command_has_required_query_option_and_supports_all_contexts() {
		let cmd = command();
		assert_eq!(cmd.name, COMMAND_NAME);
		assert_eq!(cmd.kind, CommandType::ChatInput);
		assert_eq!(cmd.options.len(), 1);
		let option = &cmd.options[0];
		assert_eq!(option.name, QUERY_OPTION_NAME);
		assert_eq!(option.kind, CommandOptionType::String);
		assert_eq!(option.required, Some(true));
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
