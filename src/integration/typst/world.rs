use std::{
	path::{Path, PathBuf},
	str::FromStr,
	sync::Arc,
};

use image_webp::{ColorType, WebPEncoder};
use time::OffsetDateTime;
use typst::{
	diag::{FileError, FileResult, PackageError},
	foundations::{Bytes, Datetime, Duration as TypstDuration},
	syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot},
	text::{Font, FontBook},
	utils::{LazyHash, Scalar},
	Library, LibraryExt, World,
};
use typst_kit::{
	files::{FileLoader, FileStore},
	fonts::{self, FontStore},
};
use typst_layout::PagedDocument;

use super::{
	diag::format_diagnostics,
	package::{sanitize_file_error, FirstError, UniversePackageCache, PREVIEW_NAMESPACE},
	RenderError, RenderOutput,
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Theme {
	#[default]
	Dark,
	White,
	Transparent,
}

impl Theme {
	pub(crate) const fn as_str(self) -> &'static str {
		match self {
			Self::Dark => "dark",
			Self::White => "white",
			Self::Transparent => "transparent",
		}
	}

	const fn page_fill(self) -> &'static str {
		match self {
			// Discord dark-mode code block background (--background-secondary).
			Self::Dark => "rgb(\"#2b2d31\")",
			Self::White => "white",
			Self::Transparent => "none",
		}
	}

	const fn text_preamble(self) -> &'static str {
		match self {
			Self::Dark => "#set text(fill: white)\n",
			Self::White | Self::Transparent => "",
		}
	}
}

impl FromStr for Theme {
	type Err = ();

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		match s {
			"dark" => Ok(Self::Dark),
			"white" => Ok(Self::White),
			"transparent" => Ok(Self::Transparent),
			_ => Err(()),
		}
	}
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageWidth {
	#[default]
	Default,
	Auto,
}

impl PageWidth {
	pub(crate) const fn as_str(self) -> &'static str {
		match self {
			Self::Default => "default",
			Self::Auto => "auto",
		}
	}

	const fn typst_expr(self) -> &'static str {
		match self {
			Self::Default => "225pt",
			Self::Auto => "auto",
		}
	}
}

impl FromStr for PageWidth {
	type Err = ();

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		match s {
			"default" => Ok(Self::Default),
			"auto" => Ok(Self::Auto),
			_ => Err(()),
		}
	}
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RenderOptions {
	pub(crate) theme: Theme,
	pub(crate) width: PageWidth,
}

fn build_preamble(options: RenderOptions) -> String {
	format!(
		"#set page(width: {}, height: auto, margin: 10pt, fill: {})\n{}",
		options.width.typst_expr(),
		options.theme.page_fill(),
		options.theme.text_preamble(),
	)
}

// Targets ~1 megapixel so small snippets are zoomed and large pages stay bounded.
const DESIRED_RESOLUTION: f64 = 1000.0;
const MAX_PIXELS_PER_POINT: f64 = 5.0;
const MAX_DIM_PT: f64 = 3072.0;
const MAX_WEBP_MIB: usize = 10;
const MAX_WEBP_BYTES: usize = MAX_WEBP_MIB * 1024 * 1024;
const COMEMO_EVICT_AGE: usize = 10;

fn pixel_per_pt(width_pt: f64, height_pt: f64) -> Option<f64> {
	if !width_pt.is_finite() || !height_pt.is_finite() || width_pt <= 0.0 || height_pt <= 0.0 {
		return None;
	}
	let area = width_pt * height_pt;
	if !area.is_finite() || area <= 0.0 {
		return None;
	}
	Some((DESIRED_RESOLUTION / area.sqrt()).min(MAX_PIXELS_PER_POINT))
}

pub(super) struct TypstRenderer {
	library: LazyHash<Library>,
	fonts: FontStore,
	packages: Arc<UniversePackageCache>,
}

impl TypstRenderer {
	pub(super) fn new(
		package_cache_dir: PathBuf,
		font_dir: Option<PathBuf>,
		runtime: tokio::runtime::Runtime,
	) -> Self {
		let mut font_store = FontStore::new();
		if let Some(dir) = font_dir {
			load_fonts_from_dir(&mut font_store, &dir);
		}
		font_store.extend(fonts::embedded());
		Self {
			library: LazyHash::new(Library::default()),
			fonts: font_store,
			packages: Arc::new(UniversePackageCache::new(package_cache_dir, runtime)),
		}
	}

	pub(super) fn render(
		&self,
		code: &str,
		options: RenderOptions,
	) -> Result<RenderOutput, RenderError> {
		let preamble = build_preamble(options);
		let preamble_lines = preamble.bytes().filter(|&b| b == b'\n').count();
		let mut source = String::with_capacity(preamble.len() + code.len());
		source.push_str(&preamble);
		source.push_str(code);

		let main_id =
			RootedPath::new(VirtualRoot::Project, VirtualPath::new("main.typ").unwrap()).intern();
		let first_error = Arc::new(FirstError::new());
		let world = SandboxWorld {
			renderer: self,
			main_id,
			now: OffsetDateTime::now_utc(),
			files: FileStore::new(SandboxLoader {
				main_id,
				main_bytes: Bytes::from_string(source),
				packages: self.packages.clone(),
				first_error: first_error.clone(),
			}),
		};

		let compile_result = typst::compile::<PagedDocument>(&world).output;
		typst::comemo::evict(COMEMO_EVICT_AGE);

		if let Some(err) = first_error.take() {
			return Err(RenderError::Internal(err));
		}

		let document = compile_result.map_err(|errors| {
			let main_source = world.source(world.main_id).ok();
			RenderError::User(format_diagnostics(
				world.main_id,
				main_source.as_ref(),
				preamble_lines,
				&errors,
			))
		})?;

		let page_count = document.pages().len();
		let Some(page) = document.pages().first() else {
			return Err(RenderError::User("document has no pages".to_owned()));
		};

		let size = page.frame.size();
		let width_pt = size.x.to_pt();
		let height_pt = size.y.to_pt();
		if !width_pt.is_finite() || width_pt > MAX_DIM_PT {
			return Err(RenderError::User(format!(
				"Rendered image too wide (max {MAX_DIM_PT}pt)"
			)));
		}
		if !height_pt.is_finite() || height_pt > MAX_DIM_PT {
			return Err(RenderError::User(format!(
				"Rendered image too tall (max {MAX_DIM_PT}pt)"
			)));
		}
		let Some(ppp) = pixel_per_pt(width_pt, height_pt) else {
			return Err(RenderError::User(
				"Rendered page has invalid size".to_owned(),
			));
		};

		let pixmap = typst_render::render(
			page,
			&typst_render::RenderOptions {
				pixel_per_pt: Scalar::new(ppp),
				render_bleed: false,
			},
		);

		let mut rgba = Vec::with_capacity(pixmap.data().len());
		for pixel in pixmap.pixels() {
			let c = pixel.demultiply();
			rgba.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
		}

		// Lossless WebP is smaller and faster for flat-color vector text/math; lossless AVIF is poor and lossy AVIF blurs text edges.
		let mut out = Vec::new();
		WebPEncoder::new(&mut out)
			.encode(&rgba, pixmap.width(), pixmap.height(), ColorType::Rgba8)
			.map_err(RenderError::internal)?;
		if out.len() > MAX_WEBP_BYTES {
			return Err(RenderError::User(format!(
				"Rendered image too large (max {MAX_WEBP_MIB} MiB)"
			)));
		}
		Ok(RenderOutput {
			webp: out,
			page_count,
		})
	}
}

fn load_fonts_from_dir(store: &mut FontStore, dir: &Path) {
	let entries = match std::fs::read_dir(dir) {
		Ok(entries) => entries,
		Err(err) => {
			eprintln!("failed to read font directory {}: {err}", dir.display());
			return;
		}
	};
	for entry in entries {
		let entry = match entry {
			Ok(entry) => entry,
			Err(err) => {
				eprintln!(
					"failed to read font directory entry in {}: {err}",
					dir.display()
				);
				continue;
			}
		};
		let path = entry.path();
		let file_type = match entry.file_type() {
			Ok(ft) => ft,
			Err(err) => {
				eprintln!("failed to stat font path {}: {err}", path.display());
				continue;
			}
		};
		if file_type.is_dir() {
			load_fonts_from_dir(store, &path);
		} else if file_type.is_file() || (file_type.is_symlink() && path.is_file()) {
			let data = match std::fs::read(&path) {
				Ok(data) => data,
				Err(err) => {
					eprintln!("failed to read font file {}: {err}", path.display());
					continue;
				}
			};
			for font in Font::iter(Bytes::new(data)) {
				let info = font.info().clone();
				store.push((font, info));
			}
		}
	}
}

struct SandboxLoader {
	main_id: FileId,
	main_bytes: Bytes,
	packages: Arc<UniversePackageCache>,
	first_error: Arc<FirstError>,
}

impl FileLoader for SandboxLoader {
	fn load(&self, id: FileId) -> FileResult<Bytes> {
		if id == self.main_id {
			return Ok(self.main_bytes.clone());
		}
		match id.root() {
			VirtualRoot::Project => Err(FileError::AccessDenied),
			VirtualRoot::Package(spec) => {
				if spec.namespace != PREVIEW_NAMESPACE {
					return Err(FileError::Package(PackageError::NotFound(spec.clone())));
				}
				self.packages
					.obtain(spec, &self.first_error)?
					.load(id.vpath())
					.map_err(|err| sanitize_file_error(err, id.vpath()))
			}
		}
	}
}

struct SandboxWorld<'a> {
	renderer: &'a TypstRenderer,
	main_id: FileId,
	now: OffsetDateTime,
	files: FileStore<SandboxLoader>,
}

impl World for SandboxWorld<'_> {
	fn library(&self) -> &LazyHash<Library> {
		&self.renderer.library
	}

	fn book(&self) -> &LazyHash<FontBook> {
		self.renderer.fonts.book()
	}

	fn main(&self) -> FileId {
		self.main_id
	}

	fn source(&self, id: FileId) -> FileResult<Source> {
		self.files.source(id)
	}

	fn file(&self, id: FileId) -> FileResult<Bytes> {
		self.files.file(id)
	}

	fn font(&self, index: usize) -> Option<Font> {
		self.renderer.fonts.font(index)
	}

	fn today(&self, offset: Option<TypstDuration>) -> Option<Datetime> {
		let dt = match offset {
			None => self.now,
			Some(offset) => {
				let secs = offset.seconds().trunc();
				if !secs.is_finite() || secs < i64::MIN as f64 || secs >= i64::MAX as f64 {
					return None;
				}
				self.now.checked_add(time::Duration::seconds(secs as i64))?
			}
		};
		let date = dt.date();
		Datetime::from_ymd(date.year(), date.month() as u8, date.day())
	}
}

#[cfg(test)]
mod tests {
	use std::io::Cursor;

	use image_webp::WebPDecoder;

	use super::*;

	fn test_renderer() -> TypstRenderer {
		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_time()
			.enable_io()
			.build()
			.unwrap();
		TypstRenderer::new(std::env::temp_dir(), None, rt)
	}

	#[test]
	fn render_math_to_webp() {
		let renderer = test_renderer();
		let output = renderer.render("$x^2$", RenderOptions::default()).unwrap();
		assert_eq!(output.page_count, 1);
		assert!(output.webp.starts_with(b"RIFF"));
		assert_eq!(&output.webp[8..12], b"WEBP");
		let decoder = WebPDecoder::new(Cursor::new(&output.webp)).unwrap();
		assert_eq!(decoder.dimensions().0, 1125);
	}

	#[test]
	fn adaptive_pixel_per_pt() {
		assert_eq!(pixel_per_pt(225.0, 30.0), Some(MAX_PIXELS_PER_POINT));
		assert!((pixel_per_pt(225.0, 400.0).unwrap() - (1000.0 / 300.0)).abs() < 1e-12);
		assert_eq!(pixel_per_pt(1000.0, 1000.0), Some(1.0));
		assert_eq!(pixel_per_pt(0.0, 100.0), None);
		assert_eq!(pixel_per_pt(-10.0, -10.0), None);
		assert_eq!(pixel_per_pt(f64::NAN, 100.0), None);
		assert_eq!(pixel_per_pt(f64::INFINITY, 100.0), None);
	}

	#[test]
	fn syntax_error_is_user_error() {
		let renderer = test_renderer();
		for theme in [Theme::Dark, Theme::White, Theme::Transparent] {
			for width in [PageWidth::Default, PageWidth::Auto] {
				let opts = RenderOptions { theme, width };
				let err = renderer.render("#let x =", opts).unwrap_err();
				match err {
					RenderError::User(msg) => {
						assert!(
							msg.contains("1:"),
							"expected user line 1 for {opts:?}, got: {msg}"
						);
					}
					RenderError::Internal(detail) => {
						panic!("expected user error for {opts:?}, got internal: {detail}")
					}
				}
			}
		}
	}

	#[test]
	fn transparent_theme_has_transparent_corner() {
		let renderer = test_renderer();
		let opts = RenderOptions {
			theme: Theme::Transparent,
			width: PageWidth::Default,
		};
		let output = renderer.render("$x^2$", opts).unwrap();
		let mut decoder = WebPDecoder::new(Cursor::new(&output.webp)).unwrap();
		assert!(decoder.has_alpha());
		let mut pixels = vec![0u8; decoder.output_buffer_size().unwrap()];
		decoder.read_image(&mut pixels).unwrap();
		assert!(
			pixels[3] < 255,
			"expected transparent corner, alpha={}",
			pixels[3]
		);
	}

	#[test]
	fn white_theme_has_white_corner() {
		let renderer = test_renderer();
		let opts = RenderOptions {
			theme: Theme::White,
			width: PageWidth::Default,
		};
		let output = renderer.render("$x^2$", opts).unwrap();
		let mut decoder = WebPDecoder::new(Cursor::new(&output.webp)).unwrap();
		let mut pixels = vec![0u8; decoder.output_buffer_size().unwrap()];
		decoder.read_image(&mut pixels).unwrap();
		assert_eq!(&pixels[..3], &[255, 255, 255]);
	}

	#[test]
	fn auto_width_is_narrower_than_default() {
		let renderer = test_renderer();
		let default_out = renderer
			.render(
				"$x$",
				RenderOptions {
					theme: Theme::Dark,
					width: PageWidth::Default,
				},
			)
			.unwrap();
		let auto_out = renderer
			.render(
				"$x$",
				RenderOptions {
					theme: Theme::Dark,
					width: PageWidth::Auto,
				},
			)
			.unwrap();
		let default_w = WebPDecoder::new(Cursor::new(&default_out.webp))
			.unwrap()
			.dimensions()
			.0;
		let auto_w = WebPDecoder::new(Cursor::new(&auto_out.webp))
			.unwrap()
			.dimensions()
			.0;
		assert!(
			auto_w < default_w,
			"expected auto width ({auto_w}) < default width ({default_w})"
		);
	}

	#[test]
	fn reject_too_tall_page() {
		let renderer = test_renderer();
		let err = renderer
			.render("#block(height: 5000pt)", RenderOptions::default())
			.unwrap_err();
		assert!(
			matches!(err, RenderError::User(msg) if msg == format!("Rendered image too tall (max {MAX_DIM_PT}pt)"))
		);
	}

	#[test]
	fn reject_too_wide_page() {
		let renderer = test_renderer();
		let err = renderer
			.render("#set page(width: 5000pt)\nhello", RenderOptions::default())
			.unwrap_err();
		assert!(
			matches!(err, RenderError::User(msg) if msg == format!("Rendered image too wide (max {MAX_DIM_PT}pt)"))
		);
	}

	#[test]
	fn reject_filesystem_read() {
		let renderer = test_renderer();
		assert!(matches!(
			renderer.render(r#"#read("/etc/passwd")"#, RenderOptions::default()),
			Err(RenderError::User(_))
		));
	}

	#[test]
	fn reject_local_package_import() {
		let renderer = test_renderer();
		assert!(matches!(
			renderer.render(r#"#import "@local/x:0.1.0""#, RenderOptions::default()),
			Err(RenderError::User(_))
		));
	}
}
