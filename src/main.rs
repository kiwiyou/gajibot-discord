use gajibot::command::CommandHandler;

use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Layer};
use twilight_gateway::{Intents, ShardId};

fn main() -> std::process::ExitCode {
	if std::env::args_os()
		.nth(1)
		.is_some_and(|arg| arg == "typst-render")
	{
		return gajibot::integration::run_typst_worker();
	}

	let rt = tokio::runtime::Builder::new_multi_thread()
		.enable_time()
		.enable_io()
		.build()
		.unwrap();

	let _guard = rt.enter();

	let fmt_filter = EnvFilter::new("info").add_directive("opentelemetry=debug".parse().unwrap());
	let fmt_layer = tracing_subscriber::fmt::Layer::new()
		.with_thread_names(true)
		.with_filter(fmt_filter);

	let registry = tracing_subscriber::registry().with(fmt_layer);

	#[cfg(feature = "otel")]
	let (registry, _log) = {
		use hyper_rustls::{ConfigBuilderExt, HttpsConnectorBuilder};
		use opentelemetry::trace::TracerProvider;
		use opentelemetry_otlp::WithHttpConfig;

		let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
		let tls_config = rustls::ClientConfig::builder_with_provider(provider)
			.with_safe_default_protocol_versions()
			.unwrap()
			.try_with_platform_verifier()
			.unwrap()
			.with_no_client_auth();
		let https_config = HttpsConnectorBuilder::new()
			.with_tls_config(tls_config)
			.https_or_http()
			.enable_all_versions()
			.build();
		let http_client = opentelemetry_http::hyper::HyperClient::new(
			https_config,
			std::time::Duration::from_secs(5),
			None,
		);

		let otlp_metric_exporter = opentelemetry_otlp::MetricExporter::builder()
			.with_http()
			.with_http_client(http_client.clone())
			.build()
			.unwrap();
		let otel_metric_provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
		.with_reader(opentelemetry_sdk::metrics::periodic_reader_with_async_runtime::PeriodicReader::builder(otlp_metric_exporter, opentelemetry_sdk::runtime::Tokio).build())
			.build();
		opentelemetry::global::set_meter_provider(otel_metric_provider);

		let otel_propagator = opentelemetry_sdk::propagation::TraceContextPropagator::new();
		opentelemetry::global::set_text_map_propagator(otel_propagator);

		let otlp_span_exporter = opentelemetry_otlp::SpanExporter::builder()
			.with_http()
			.with_http_client(http_client.clone())
			.build()
			.unwrap();
		let otel_tracer_provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
			.with_span_processor(
				opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor::builder(otlp_span_exporter, opentelemetry_sdk::runtime::Tokio).build(),
			)
			.build();
		let tracer = otel_tracer_provider.tracer("gajibot");
		opentelemetry::global::set_tracer_provider(otel_tracer_provider);
		let span_layer = tracing_opentelemetry::layer().with_tracer(tracer);

		let otlp_log_exporter = opentelemetry_otlp::LogExporter::builder()
			.with_http()
			.with_http_client(http_client)
			.build()
			.unwrap();
		let otel_log_provider = opentelemetry_sdk::logs::SdkLoggerProvider::builder()
			.with_log_processor(opentelemetry_sdk::logs::log_processor_with_async_runtime::BatchLogProcessor::builder(
          otlp_log_exporter,
          opentelemetry_sdk::runtime::Tokio,
      )
      .build())
			.build();

		// prevent telemetry-induced-telemetry
		// https://github.com/open-telemetry/opentelemetry-rust/issues/2877
		let otel_filter = EnvFilter::new("info")
			.add_directive("hyper=off".parse().unwrap())
			.add_directive("tonic=off".parse().unwrap())
			.add_directive("h2=off".parse().unwrap())
			.add_directive("reqwest=off".parse().unwrap());
		let otel_layer =
			opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::builder(
				&otel_log_provider,
			)
			.build()
			.with_filter(otel_filter);
		(
			registry.with(span_layer).with(otel_layer),
			otel_log_provider,
		)
	};

	registry.init();

	rt.block_on(run_bot());
	std::process::ExitCode::SUCCESS
}

async fn run_bot() {
	let config = gajibot::config::Config::load();
	let mut shard = twilight_gateway::Shard::new(
		ShardId::ONE,
		config.token.clone(),
		Intents::GUILD_MESSAGES | Intents::MESSAGE_CONTENT,
	);
	CommandHandler::new(config).run(&mut shard).await
}
