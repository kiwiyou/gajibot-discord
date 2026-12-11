use http_body_util::Full;
use hyper::body::Bytes;
use hyper_rustls::{ConfigBuilderExt, HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
	client::legacy::{connect::HttpConnector, Client},
	rt::TokioExecutor,
};

pub(super) fn https_client() -> Client<HttpsConnector<HttpConnector>, Full<Bytes>> {
	let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
	let tls_config = rustls::ClientConfig::builder_with_provider(provider)
		.with_safe_default_protocol_versions()
		.unwrap()
		.try_with_platform_verifier()
		.unwrap()
		.with_no_client_auth();
	let https_config = HttpsConnectorBuilder::new()
		.with_tls_config(tls_config)
		.https_only()
		.enable_http2()
		.build();
	Client::builder(TokioExecutor::new()).build(https_config)
}
