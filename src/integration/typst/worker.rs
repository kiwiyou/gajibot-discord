use std::{
	io::{self, Read, Write as _},
	path::{Path, PathBuf},
	process::{ExitCode, Output, Stdio},
	time::Duration,
};

use tokio::io::AsyncWriteExt;
use tracing::{error, warn};

use super::{
	cgroup::RenderCgroup,
	diag::MAX_USER_ERROR_CHARS,
	world::{PageWidth, RenderOptions, Theme, TypstRenderer},
	RenderError, RenderOutput,
};
use crate::config::Typst as TypstConfig;

const MAX_STDIN_KIB: usize = 64;
const MAX_STDIN_BYTES: usize = MAX_STDIN_KIB * 1024;
const MAX_LOGGED_STDERR_BYTES: usize = 8 * 1024;
const WORKER_WALL_TIMEOUT: Duration = Duration::from_secs(15);
const PAGES_STDERR_PREFIX: &str = "PAGES:";

const EXIT_OK: i32 = 0;
const EXIT_INTERNAL: i32 = 1;
const EXIT_USER: i32 = 2;

#[repr(u8)]
enum WorkerExit {
	Ok = EXIT_OK as u8,
	Internal = EXIT_INTERNAL as u8,
	User = EXIT_USER as u8,
}

impl From<WorkerExit> for ExitCode {
	fn from(code: WorkerExit) -> Self {
		Self::from(code as u8)
	}
}

fn parse_worker_args<I, S>(args: I) -> Result<RenderOptions, String>
where
	I: IntoIterator<Item = S>,
	S: AsRef<str>,
{
	let mut options = RenderOptions::default();
	let mut iter = args.into_iter();
	while let Some(arg) = iter.next() {
		match arg.as_ref() {
			"--theme" => {
				let val = iter
					.next()
					.ok_or_else(|| "missing value for --theme".to_owned())?;
				options.theme = val
					.as_ref()
					.parse::<Theme>()
					.map_err(|()| format!("unknown --theme value: {}", val.as_ref()))?;
			}
			"--width" => {
				let val = iter
					.next()
					.ok_or_else(|| "missing value for --width".to_owned())?;
				options.width = val
					.as_ref()
					.parse::<PageWidth>()
					.map_err(|()| format!("unknown --width value: {}", val.as_ref()))?;
			}
			other => return Err(format!("unknown worker argument: {other}")),
		}
	}
	Ok(options)
}

pub fn run_typst_worker() -> ExitCode {
	let options = match parse_worker_args(std::env::args().skip(2)) {
		Ok(options) => options,
		Err(err) => {
			eprintln!("{err}");
			return WorkerExit::Internal.into();
		}
	};

	let Some(package_cache_dir) = std::env::var_os("TYPST_PACKAGE_CACHE_DIR").map(PathBuf::from)
	else {
		eprintln!("missing TYPST_PACKAGE_CACHE_DIR");
		return WorkerExit::Internal.into();
	};
	let font_dir = std::env::var_os("TYPST_FONT_DIR").map(PathBuf::from);

	let mut input = Vec::new();
	if let Err(err) = io::stdin()
		.take((MAX_STDIN_BYTES + 1) as u64)
		.read_to_end(&mut input)
	{
		eprintln!("failed to read stdin: {err}");
		return WorkerExit::Internal.into();
	}
	if input.len() > MAX_STDIN_BYTES {
		let msg = format!("Input too large (max {MAX_STDIN_KIB} KiB)");
		let _ = io::stdout().write_all(msg.as_bytes());
		return WorkerExit::User.into();
	}
	let code = match String::from_utf8(input) {
		Ok(code) => code,
		Err(_) => {
			let _ = io::stdout().write_all(b"Input is not valid UTF-8");
			return WorkerExit::User.into();
		}
	};

	let rt = match tokio::runtime::Builder::new_current_thread()
		.enable_io()
		.enable_time()
		.build()
	{
		Ok(rt) => rt,
		Err(err) => {
			eprintln!("failed to create tokio runtime: {err}");
			return WorkerExit::Internal.into();
		}
	};

	let renderer = TypstRenderer::new(package_cache_dir, font_dir, rt);
	match renderer.render(&code, options) {
		Ok(output) => {
			if output.page_count > 1 {
				eprintln!("{PAGES_STDERR_PREFIX}{}", output.page_count);
			}
			let mut stdout = io::stdout().lock();
			if let Err(err) = stdout.write_all(&output.webp).and_then(|()| stdout.flush()) {
				eprintln!("failed to write webp to stdout: {err}");
				return WorkerExit::Internal.into();
			}
			WorkerExit::Ok.into()
		}
		Err(RenderError::User(msg)) => {
			debug_assert!(msg.chars().count() <= MAX_USER_ERROR_CHARS);
			let mut stdout = io::stdout().lock();
			let _ = stdout
				.write_all(msg.as_bytes())
				.and_then(|()| stdout.flush());
			WorkerExit::User.into()
		}
		Err(RenderError::Internal(err)) => {
			eprintln!("{err}");
			WorkerExit::Internal.into()
		}
	}
}

pub(crate) async fn render_in_worker(
	config: &TypstConfig,
	cgroup_dir: &Path,
	render_id: &str,
	code: &str,
	options: RenderOptions,
) -> Result<RenderOutput, RenderError> {
	let exe = std::env::current_exe().map_err(RenderError::internal)?;
	render_in_worker_exe(&exe, config, cgroup_dir, render_id, code, options).await
}

async fn render_in_worker_exe(
	exe: &Path,
	config: &TypstConfig,
	cgroup_dir: &Path,
	render_id: &str,
	code: &str,
	options: RenderOptions,
) -> Result<RenderOutput, RenderError> {
	std::fs::create_dir_all(&config.package_cache_dir).map_err(RenderError::internal)?;
	let cg = RenderCgroup::create(cgroup_dir, render_id, config.memory_limit_mb)
		.map_err(RenderError::internal)?;

	let mut cmd = tokio::process::Command::new(exe);
	cmd.args([
		"typst-render",
		"--theme",
		options.theme.as_str(),
		"--width",
		options.width.as_str(),
	])
	.env_clear()
	.env("TYPST_PACKAGE_CACHE_DIR", &config.package_cache_dir)
	.current_dir(&config.package_cache_dir)
	.stdin(Stdio::piped())
	.stdout(Stdio::piped())
	.stderr(Stdio::piped())
	.kill_on_drop(true);
	if let Some(font_dir) = &config.font_dir {
		cmd.env("TYPST_FONT_DIR", font_dir);
	}

	let child = cmd.spawn().map_err(RenderError::internal)?;
	let pid = child
		.id()
		.ok_or_else(|| RenderError::internal("typst worker exited before reading pid"))?;
	// Worker blocks on stdin, so no user code runs before it is moved into the cgroup.
	cg.add_pid(pid).map_err(RenderError::internal)?;

	let timed = tokio::time::timeout(WORKER_WALL_TIMEOUT, async {
		let mut child = child;
		if let Some(mut stdin) = child.stdin.take() {
			let _ = stdin.write_all(code.as_bytes()).await;
			drop(stdin);
		}
		child.wait_with_output().await
	})
	.await;

	let output = match timed {
		Ok(Ok(output)) => Some(output),
		Ok(Err(err)) => return Err(RenderError::internal(err)),
		Err(_) => {
			cg.kill();
			None
		}
	};

	let oom_killed = cg.oom_killed();
	let log_info = output
		.as_ref()
		.map(|o| (o.status.to_string(), o.stderr.clone()));
	let result = classify_worker_outcome(output, oom_killed, config.memory_limit_mb);
	if let Err(ref err) = result {
		if let Some((status, stderr)) = log_info {
			if !stderr.is_empty() || matches!(err, RenderError::Internal(_)) {
				let capped = truncate_utf8_bytes(&stderr, MAX_LOGGED_STDERR_BYTES);
				match err {
					RenderError::User(_) => warn!(%status, stderr = %capped, "typst worker stderr"),
					RenderError::Internal(_) => {
						error!(%status, stderr = %capped, "typst worker failed");
					}
				}
			}
		}
	}
	result
}

fn classify_worker_outcome(
	output: Option<Output>,
	oom_killed: bool,
	memory_limit_mb: u64,
) -> Result<RenderOutput, RenderError> {
	if oom_killed {
		return Err(RenderError::User(format!(
			"Rendering used too much memory (max {memory_limit_mb} MiB)"
		)));
	}
	let Some(output) = output else {
		return Err(RenderError::User("Rendering took too long".to_owned()));
	};
	let stderr_str = String::from_utf8_lossy(&output.stderr);
	match output.status.code() {
		Some(EXIT_OK) => {
			let page_count = stderr_str
				.lines()
				.find_map(|line| {
					line.strip_prefix(PAGES_STDERR_PREFIX)?
						.parse::<usize>()
						.ok()
				})
				.filter(|&n| n > 0)
				.unwrap_or(1);
			Ok(RenderOutput {
				webp: output.stdout,
				page_count,
			})
		}
		Some(EXIT_USER) => Err(RenderError::User(
			String::from_utf8_lossy(&output.stdout).into_owned(),
		)),
		_ => {
			let capped_stderr = truncate_utf8_bytes(&output.stderr, MAX_LOGGED_STDERR_BYTES);
			Err(RenderError::internal(format!(
				"typst worker failed ({}): {capped_stderr}",
				output.status
			)))
		}
	}
}

fn truncate_utf8_bytes(bytes: &[u8], max_bytes: usize) -> String {
	let slice = &bytes[..bytes.len().min(max_bytes)];
	String::from_utf8_lossy(slice).into_owned()
}

#[cfg(test)]
mod tests {
	use std::os::unix::process::ExitStatusExt;
	use std::process::ExitStatus;

	use super::*;
	use crate::integration::typst::cgroup::init_typst_cgroup;

	fn make_output(code: i32, stdout: &[u8], stderr: &[u8]) -> Output {
		Output {
			status: ExitStatus::from_raw(code << 8),
			stdout: stdout.to_vec(),
			stderr: stderr.to_vec(),
		}
	}

	#[test]
	fn classify_worker_outcomes() {
		let ok = classify_worker_outcome(
			Some(make_output(EXIT_OK, b"RIFF1234WEBP", b"PAGES:3\n")),
			false,
			512,
		)
		.unwrap();
		assert_eq!(ok.webp, b"RIFF1234WEBP");
		assert_eq!(ok.page_count, 3);

		let user = classify_worker_outcome(
			Some(make_output(EXIT_USER, b"1:1: syntax error", b"")),
			false,
			512,
		)
		.unwrap_err();
		assert!(matches!(user, RenderError::User(msg) if msg == "1:1: syntax error"));

		let timeout = classify_worker_outcome(None, false, 512).unwrap_err();
		assert!(matches!(timeout, RenderError::User(msg) if msg == "Rendering took too long"));

		let oom = classify_worker_outcome(None, true, 512).unwrap_err();
		assert!(
			matches!(oom, RenderError::User(msg) if msg == "Rendering used too much memory (max 512 MiB)")
		);

		let internal = classify_worker_outcome(
			Some(make_output(EXIT_INTERNAL, b"", b"internal failure")),
			false,
			512,
		)
		.unwrap_err();
		assert!(
			matches!(internal, RenderError::Internal(err) if err.to_string().contains("internal failure"))
		);
	}

	#[test]
	fn parse_worker_args_strict() {
		assert_eq!(
			parse_worker_args(Vec::<&str>::new()),
			Ok(RenderOptions::default())
		);
		assert_eq!(
			parse_worker_args(["--theme", "transparent", "--width", "auto"]),
			Ok(RenderOptions {
				theme: Theme::Transparent,
				width: PageWidth::Auto,
			})
		);
		assert!(parse_worker_args(["--theme", "sepia"]).is_err());
		assert!(parse_worker_args(["--width", "wide"]).is_err());
		assert!(parse_worker_args(["--theme"]).is_err());
		assert!(parse_worker_args(["--bogus"]).is_err());
	}

	#[test]
	#[ignore]
	fn worker_enforces_cgroup_limits() {
		let exe = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/debug/gajibot");
		assert!(exe.exists(), "build target/debug/gajibot before running");
		let cgroup_dir = init_typst_cgroup();
		// Verify idempotency when already inside .../bot.
		assert_eq!(init_typst_cgroup(), cgroup_dir);

		let cache_dir = tempfile::tempdir().unwrap();
		let config = TypstConfig {
			package_cache_dir: cache_dir.path().to_path_buf(),
			font_dir: None,
			max_concurrent: 2,
			memory_limit_mb: 512,
		};
		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.enable_io()
			.build()
			.unwrap();

		let ok = rt
			.block_on(render_in_worker_exe(
				&exe,
				&config,
				&cgroup_dir,
				"test-ok",
				"$x^2$",
				RenderOptions::default(),
			))
			.unwrap();
		assert!(ok.webp.starts_with(b"RIFF"));
		assert_eq!(&ok.webp[8..12], b"WEBP");
		assert_eq!(ok.page_count, 1);

		let multi = rt
			.block_on(render_in_worker_exe(
				&exe,
				&config,
				&cgroup_dir,
				"test-multi",
				"a #pagebreak() b",
				RenderOptions::default(),
			))
			.unwrap();
		assert_eq!(multi.page_count, 2);

		let oom = rt
			.block_on(render_in_worker_exe(
				&exe,
				&config,
				&cgroup_dir,
				"test-oom",
				"#let a = range(100000000).map(x => x)",
				RenderOptions::default(),
			))
			.unwrap_err();
		assert!(
			matches!(oom, RenderError::User(msg) if msg == "Rendering used too much memory (max 512 MiB)")
		);

		let timeout = rt
			.block_on(render_in_worker_exe(
				&exe,
				&config,
				&cgroup_dir,
				"test-cpu",
				"#let x = 0\n#for _ in range(9999) { for _ in range(9999) { x += 1 } }",
				RenderOptions::default(),
			))
			.unwrap_err();
		assert!(matches!(timeout, RenderError::User(msg) if msg == "Rendering took too long"));

		for name in [
			"render-test-ok",
			"render-test-multi",
			"render-test-oom",
			"render-test-cpu",
		] {
			assert!(
				!cgroup_dir.join(name).exists(),
				"cgroup {name} was not cleaned up"
			);
		}
	}
}
