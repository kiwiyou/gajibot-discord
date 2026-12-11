use std::{
	io::{self, Cursor, Read},
	path::{Path, PathBuf},
	sync::Mutex,
	time::Duration,
};

use flate2::read::GzDecoder;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{header, Request, StatusCode, Version};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use typst::{
	diag::{FileError, PackageError, PackageResult},
	ecow::eco_format,
	syntax::{package::PackageSpec, VirtualPath},
};
use typst_kit::files::FsRoot;

use super::BoxError;
use crate::integration::http::https_client;

pub(super) const PREVIEW_NAMESPACE: &str = "preview";
const UNIVERSE_BASE_URL: &str = "https://packages.typst.org/preview";
const USER_AGENT: &str = concat!("gajibot/", env!("GIT_REV"));
const MAX_PACKAGE_MIB: usize = 32;
const MAX_PACKAGE_BYTES: usize = MAX_PACKAGE_MIB * 1024 * 1024;
const MAX_DECOMPRESSED_MIB: u64 = 64;
const MAX_DECOMPRESSED_BYTES: u64 = MAX_DECOMPRESSED_MIB * 1024 * 1024;
const PACKAGE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(8);

pub(super) struct FirstError(Mutex<Option<BoxError>>);

impl FirstError {
	pub(super) fn new() -> Self {
		Self(Mutex::new(None))
	}

	pub(super) fn record(&self, err: impl Into<BoxError>) {
		let mut guard = self.0.lock().unwrap();
		if guard.is_none() {
			*guard = Some(err.into());
		}
	}

	pub(super) fn take(&self) -> Option<BoxError> {
		self.0.lock().unwrap().take()
	}
}

pub(super) struct UniversePackageCache {
	cache_dir: PathBuf,
	client: Client<HttpsConnector<HttpConnector>, Full<hyper::body::Bytes>>,
	runtime: tokio::runtime::Runtime,
}

impl UniversePackageCache {
	pub(super) fn new(cache_dir: PathBuf, runtime: tokio::runtime::Runtime) -> Self {
		Self {
			cache_dir,
			client: https_client(),
			runtime,
		}
	}

	pub(super) fn obtain(
		&self,
		spec: &PackageSpec,
		first_error: &FirstError,
	) -> PackageResult<FsRoot> {
		if spec.namespace != PREVIEW_NAMESPACE {
			return Err(PackageError::NotFound(spec.clone()));
		}

		let base_dir = self
			.cache_dir
			.join(PREVIEW_NAMESPACE)
			.join(spec.name.as_str());
		let package_dir = base_dir.join(spec.version.to_string());
		if package_dir.exists() {
			return Ok(FsRoot::new(package_dir));
		}

		let tarball = self.download_package(spec, first_error)?;
		if let Err(err) = std::fs::create_dir_all(&base_dir) {
			first_error.record(err);
			return Err(PackageError::Other(None));
		}
		let temp_dir = match tempfile::Builder::new()
			.prefix(".tmp-")
			.tempdir_in(&base_dir)
		{
			Ok(dir) => dir,
			Err(err) => {
				first_error.record(err);
				return Err(PackageError::Other(None));
			}
		};

		if let Err(err) = extract_package(&tarball, temp_dir.path()) {
			first_error.record(err);
			return Err(PackageError::MalformedArchive(None));
		}

		match std::fs::rename(temp_dir.path(), &package_dir) {
			Ok(()) => {
				let _ = temp_dir.keep();
				Ok(FsRoot::new(package_dir))
			}
			Err(_) if package_dir.exists() => Ok(FsRoot::new(package_dir)),
			Err(err) => {
				first_error.record(err);
				Err(PackageError::Other(None))
			}
		}
	}

	fn download_package(
		&self,
		spec: &PackageSpec,
		first_error: &FirstError,
	) -> PackageResult<Vec<u8>> {
		let client = self.client.clone();
		let url = format!("{UNIVERSE_BASE_URL}/{}-{}.tar.gz", spec.name, spec.version);

		let result: Result<Vec<u8>, DownloadError> = self.runtime.block_on(async move {
			tokio::time::timeout(PACKAGE_DOWNLOAD_TIMEOUT, async move {
				let request = Request::builder()
					.version(Version::HTTP_2)
					.uri(&url)
					.header(header::USER_AGENT, USER_AGENT)
					.body(Full::default())
					.map_err(|err| DownloadError::Internal(Box::new(err)))?;
				let response = client
					.request(request)
					.await
					.map_err(|err| DownloadError::Internal(Box::new(err)))?;
				let status = response.status();
				if status.is_redirection() {
					return Err(DownloadError::Internal(
						format!("unexpected redirect {status} downloading {url}").into(),
					));
				}
				if status == StatusCode::NOT_FOUND {
					return Err(DownloadError::NotFound);
				}
				if !status.is_success() {
					return Err(DownloadError::Internal(
						format!("HTTP {status} downloading {url}").into(),
					));
				}
				if let Some(len) = response
					.headers()
					.get(header::CONTENT_LENGTH)
					.and_then(|v| v.to_str().ok())
					.and_then(|v| v.parse::<u64>().ok())
				{
					if len > MAX_PACKAGE_BYTES as u64 {
						return Err(DownloadError::Internal(
							format!(
								"package {url} content-length {len} exceeds {MAX_PACKAGE_MIB} MiB limit"
							)
							.into(),
						));
					}
				}
				let body = Limited::new(response.into_body(), MAX_PACKAGE_BYTES)
					.collect()
					.await
					.map_err(DownloadError::Internal)?;
				Ok(body.to_bytes().to_vec())
			})
			.await
			.map_err(|_| DownloadError::TimedOut)?
		});

		match result {
			Ok(bytes) => Ok(bytes),
			Err(DownloadError::NotFound) => Err(PackageError::NotFound(spec.clone())),
			Err(DownloadError::TimedOut) => {
				first_error.record(format!("package download timed out for {spec}"));
				Err(PackageError::NetworkFailed(None))
			}
			Err(DownloadError::Internal(err)) => {
				first_error.record(err);
				Err(PackageError::NetworkFailed(None))
			}
		}
	}
}

enum DownloadError {
	NotFound,
	TimedOut,
	Internal(BoxError),
}

fn extract_package(tarball: &[u8], dest: &Path) -> io::Result<()> {
	let mut limited = GzDecoder::new(Cursor::new(tarball)).take(MAX_DECOMPRESSED_BYTES + 1);
	{
		let mut archive = tar::Archive::new(&mut limited);
		for entry in archive.entries()? {
			let mut entry = entry?;
			let entry_type = entry.header().entry_type();
			if !matches!(
				entry_type,
				tar::EntryType::Regular | tar::EntryType::Directory
			) {
				return Err(io::Error::new(
					io::ErrorKind::InvalidData,
					format!("unsupported tar entry type: {entry_type:?}"),
				));
			}
			entry.unpack_in(dest)?;
		}
	}
	if limited.limit() == 0 {
		return Err(io::Error::new(
			io::ErrorKind::InvalidData,
			format!("decompressed package exceeds {MAX_DECOMPRESSED_MIB} MiB limit"),
		));
	}
	Ok(())
}

pub(super) fn sanitize_file_error(err: FileError, vpath: &VirtualPath) -> FileError {
	match err {
		FileError::NotFound(_) => FileError::NotFound(PathBuf::from(vpath.get_with_slash())),
		FileError::Other(_) => FileError::Other(Some(eco_format!(
			"failed to read file {}",
			vpath.get_with_slash()
		))),
		other => other,
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::integration::typst::{
		world::{RenderOptions, TypstRenderer},
		RenderError,
	};

	#[test]
	fn reject_symlink_in_package_tarball() {
		let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
		{
			let mut builder = tar::Builder::new(&mut encoder);
			let mut header = tar::Header::new_gnu();
			header.set_entry_type(tar::EntryType::Symlink);
			header.set_size(0);
			header.set_cksum();
			builder
				.append_link(&mut header, "escape", "/etc/passwd")
				.unwrap();
			builder.finish().unwrap();
		}
		let tarball = encoder.finish().unwrap();

		let dest = tempfile::tempdir().unwrap();
		assert!(extract_package(&tarball, dest.path()).is_err());
	}

	#[test]
	#[ignore]
	fn live_preview_package_download_and_not_found() {
		let cache_dir = tempfile::tempdir().unwrap();
		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.enable_io()
			.build()
			.unwrap();
		let renderer = TypstRenderer::new(cache_dir.path().to_path_buf(), None, rt);

		let output = renderer
			.render(
				"#import \"@preview/cetz:0.4.2\"\n$x^2$",
				RenderOptions::default(),
			)
			.unwrap();
		assert!(output.webp.starts_with(b"RIFF"));
		assert_eq!(&output.webp[8..12], b"WEBP");

		let err = renderer
			.render(
				"#import \"@preview/nonexistent-pkg-99999:0.0.1\"",
				RenderOptions::default(),
			)
			.unwrap_err();
		assert!(
			matches!(err, RenderError::User(_)),
			"expected User error for nonexistent package, got: {err:?}"
		);
	}
}
