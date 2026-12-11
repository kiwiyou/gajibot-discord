use std::fmt;

mod cgroup;
mod diag;
mod package;
mod worker;
mod world;

pub(crate) use cgroup::init_typst_cgroup;
pub(crate) use worker::render_in_worker;
pub use worker::run_typst_worker;
pub(crate) use world::{PageWidth, RenderOptions, Theme};

pub(super) type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RenderOutput {
	pub(crate) webp: Vec<u8>,
	pub(crate) page_count: usize,
}

#[derive(Debug)]
pub(crate) enum RenderError {
	User(String),
	Internal(BoxError),
}

impl RenderError {
	pub(super) fn internal(err: impl Into<BoxError>) -> Self {
		Self::Internal(err.into())
	}
}

impl fmt::Display for RenderError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::User(msg) => f.write_str(msg),
			Self::Internal(err) => write!(f, "{err}"),
		}
	}
}

impl std::error::Error for RenderError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::User(_) => None,
			Self::Internal(err) => Some(err.as_ref()),
		}
	}
}
