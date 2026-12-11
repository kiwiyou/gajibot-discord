use std::{
	env::{var, var_os},
	path::PathBuf,
};

const DEFAULT_TYPST_MEMORY_LIMIT_MB: u64 = 512;

pub struct Config {
	pub token: String,
	pub daum: Daum,
	pub typst: Typst,
}

impl Config {
	pub fn load() -> Self {
		Self {
			token: var("TOKEN").unwrap(),
			daum: Daum {
				idk_emoji: var("DAUM_IDK_EMOJI").ok(),
				loading_emoji: var("DAUM_LOADING_EMOJI").ok(),
				maybe_url: var("DAUM_MAYBE_URL").ok(),
			},
			typst: Typst {
				package_cache_dir: var_os("TYPST_PACKAGE_CACHE_DIR").unwrap().into(),
				font_dir: var_os("TYPST_FONT_DIR").map(Into::into),
				max_concurrent: var("TYPST_MAX_CONCURRENT")
					.ok()
					.and_then(|v| v.parse::<usize>().ok())
					.filter(|&v| v > 0)
					.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from)),
				memory_limit_mb: var("TYPST_MEMORY_LIMIT_MB")
					.ok()
					.and_then(|v| v.parse::<u64>().ok())
					.filter(|&v| v > 0)
					.unwrap_or(DEFAULT_TYPST_MEMORY_LIMIT_MB),
			},
		}
	}
}

pub struct Daum {
	pub idk_emoji: Option<String>,
	pub loading_emoji: Option<String>,
	pub maybe_url: Option<String>,
}

pub struct Typst {
	pub package_cache_dir: PathBuf,
	pub font_dir: Option<PathBuf>,
	pub max_concurrent: usize,
	pub memory_limit_mb: u64,
}
