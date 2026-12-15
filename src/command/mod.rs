use std::sync::Arc;

use tracing::{error, event, info, Level};
use twilight_gateway::{Event, EventTypeFlags, StreamExt};

use crate::{config::Config, integration::DaumClient};

mod daum;
mod typst;

pub struct CommandHandler {
	config: Arc<Config>,
	client: Arc<twilight_http::Client>,
	daum_client: Arc<DaumClient>,
	typst: typst::TypstState,
}

impl CommandHandler {
	/// Should be called inside tokio runtime
	pub fn new(config: Config) -> Self {
		let token = config.token.clone();
		let typst = typst::TypstState::new(&config.typst);
		Self {
			config: Arc::new(config),
			client: Arc::new(twilight_http::Client::new(token)),
			daum_client: Arc::new(DaumClient::default()),
			typst,
		}
	}

	#[tracing::instrument(skip(self, shard), fields(discord.shard = shard.id().number()))]
	pub async fn run(&self, shard: &mut twilight_gateway::Shard) {
		let self_id = self
			.client
			.current_user()
			.await
			.unwrap()
			.model()
			.await
			.unwrap()
			.id;
		let application_id = self
			.client
			.current_user_application()
			.await
			.unwrap()
			.model()
			.await
			.unwrap()
			.id;
		self.client
			.interaction(application_id)
			.set_global_commands(&[typst::command(), daum::command()])
			.await
			.unwrap();
		info!("begin handling event");
		while let Some(receive) = shard
			.next_event(EventTypeFlags::MESSAGE_CREATE | EventTypeFlags::INTERACTION_CREATE)
			.await
		{
			match receive {
				Ok(event) => {
					event!(
						Level::INFO,
						event.type = event.kind().name(),
						event.guild.id = event.guild_id().map(|id| id.get()),
						"event received"
					);
					match event {
						Event::MessageCreate(event) => {
							if event.author.id == self_id {
								continue;
							}
							event!(
								Level::INFO,
								event.channel.id = event.channel_id.get(),
								event.message.id = event.id.get(),
								"message received"
							);
							if let Some(command) = self.extract_daum(&event) {
								tokio::spawn(command.handle());
							}
						}
						Event::InteractionCreate(event) => {
							if let Some(command) = self.extract_typst(application_id, &event) {
								tokio::spawn(command.handle());
							} else if let Some(command) =
								self.extract_daum_interaction(application_id, &event)
							{
								tokio::spawn(command.handle());
							}
						}
						_ => {}
					}
				}
				Err(e) => {
					error!(error = ?e, "error receiving events");
				}
			}
		}
		info!("end handling event");
	}
}
