use std::{
	io,
	path::{Path, PathBuf},
	time::Duration,
};

use tracing::error;

const PIDS_MAX: &str = "64";
const CPU_MAX: &str = "100000 100000";
const RMDIR_MAX_RETRIES: usize = 50;
const RMDIR_RETRY_INTERVAL: Duration = Duration::from_millis(10);

/// Discovers the process's own cgroup v2 unified directory, moves the bot process
/// into a `bot` child cgroup (idempotent if already in `.../bot`), and enables
/// `+memory +pids +cpu` on the base cgroup so sibling `render-*` cgroups inherit them.
///
/// Requires cgroup v2 unified mode (OpenRC: `rc_cgroup_mode="unified"` in `/etc/rc.conf`)
/// and write access to the service's cgroup directory (automatic as root; with
/// `command_user`, `chown` the service cgroup dir in `start_pre`). Service-wide
/// OpenRC `rc_cgroup_*` limits continue to bound both the bot and render children.
pub(crate) fn init_typst_cgroup() -> PathBuf {
	let proc_cgroup = std::fs::read_to_string("/proc/self/cgroup")
		.expect("failed to read /proc/self/cgroup (cgroup v2 unified mode is required)");
	let rel = proc_cgroup
		.lines()
		.find_map(|line| line.strip_prefix("0::"))
		.expect("missing cgroup v2 unified entry (0::...) in /proc/self/cgroup");
	let current = Path::new("/sys/fs/cgroup").join(rel.trim_start_matches('/'));

	let base = if rel.ends_with("/bot") {
		current
			.parent()
			.expect("bot cgroup has no parent")
			.to_path_buf()
	} else {
		let bot_dir = current.join("bot");
		if let Err(err) = std::fs::create_dir(&bot_dir) {
			if err.kind() != io::ErrorKind::AlreadyExists {
				panic!("failed to create bot cgroup {}: {err}", bot_dir.display());
			}
		}
		// Writing the process tgid to cgroup.procs moves all threads together.
		std::fs::write(bot_dir.join("cgroup.procs"), std::process::id().to_string())
			.unwrap_or_else(|err| {
				panic!(
					"failed to move bot process into {}: {err}",
					bot_dir.display()
				)
			});
		current
	};

	let subtree_control = base.join("cgroup.subtree_control");
	if let Err(err) = std::fs::write(&subtree_control, "+memory +pids +cpu") {
		panic!(
			"failed to enable +memory +pids +cpu in {}: {err}",
			subtree_control.display()
		);
	}
	base
}

pub(super) struct RenderCgroup {
	path: PathBuf,
}

impl RenderCgroup {
	pub(super) fn create(base: &Path, render_id: &str, memory_limit_mb: u64) -> io::Result<Self> {
		let path = base.join(format!("render-{render_id}"));
		std::fs::create_dir(&path)?;
		let cg = Self { path };

		let mem_bytes = memory_limit_mb.saturating_mul(1024 * 1024);
		for (file, value) in [
			("memory.max", mem_bytes.to_string()),
			("memory.swap.max", "0".to_owned()),
			("pids.max", PIDS_MAX.to_owned()),
			("cpu.max", CPU_MAX.to_owned()),
		] {
			std::fs::write(cg.path.join(file), value)?;
		}
		Ok(cg)
	}

	pub(super) fn add_pid(&self, pid: u32) -> io::Result<()> {
		std::fs::write(self.path.join("cgroup.procs"), pid.to_string())
	}

	pub(super) fn kill(&self) {
		let _ = std::fs::write(self.path.join("cgroup.kill"), "1");
	}

	pub(super) fn oom_killed(&self) -> bool {
		std::fs::read_to_string(self.path.join("memory.events"))
			.map(|events| parse_oom_kill(&events) > 0)
			.unwrap_or(false)
	}
}

impl Drop for RenderCgroup {
	fn drop(&mut self) {
		self.kill();
		for attempt in 0..RMDIR_MAX_RETRIES {
			match std::fs::remove_dir(&self.path) {
				Ok(()) => return,
				Err(err) if err.kind() == io::ErrorKind::NotFound => return,
				Err(err)
					if err.kind() == io::ErrorKind::ResourceBusy
						&& attempt + 1 < RMDIR_MAX_RETRIES =>
				{
					std::thread::sleep(RMDIR_RETRY_INTERVAL);
				}
				Err(err) => {
					error!(
						path = %self.path.display(),
						error = %err,
						"failed to remove render cgroup"
					);
					return;
				}
			}
		}
	}
}

fn parse_oom_kill(memory_events: &str) -> u64 {
	memory_events
		.lines()
		.find_map(|line| {
			let (key, val) = line.split_once(' ')?;
			(key == "oom_kill").then(|| val.trim().parse::<u64>().ok())?
		})
		.unwrap_or(0)
}
