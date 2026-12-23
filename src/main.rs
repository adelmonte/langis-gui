//! langis-gui: a desktop Signal client for Linux, drawn with egui on top of
//! the langis library, laid out like Signal Desktop.

mod actions;
mod permissions;
mod sticker_creator;
mod anim;
mod app;
mod notification_profiles;
mod thumbs;
mod shortcuts;
mod contact_modal;
mod audio;
mod blurhash;
mod axo_list;
mod backups;
mod avatar_editor;
mod collisions;
mod countries;
mod media_editor;
mod media_gallery;
mod call;
mod call_survey;
mod calls_tab;
mod chat;
mod chat_colors;
mod composer;
mod details;
mod diag;
mod dialog;
mod emoji_picker;
mod export;
mod format;
mod fun;
mod glyphs;
mod i18n;
mod interaction;
mod i18n_locales;
mod icons;
mod handoff;
mod kwin;
mod lightbox;
mod local_backups;
mod menu;
mod menu_bar;
mod notices;
mod panes;
mod polls;
mod profile;
#[cfg(test)]
mod screenshots;
#[cfg(test)]
mod screenshots_b;
#[cfg(test)]
mod screenshot_readme;
mod scroll;
mod search;
mod settings;
mod sidebar;
mod sounds;
mod spell;
mod startup;
mod stories;
mod unread_reminders;
mod symbols;
mod theme;
mod tray;
mod wlclip;
mod view;
mod video;
mod voice;
mod wayland_dnd;
mod widgets;
mod window_state;

use std::path::PathBuf;

/// How many people's stories are unread, for the Stories tab's badge.
pub fn stories_unread(app: &app::App) -> u32 {
    let mut whose: Vec<String> = app
        .panes
        .stories
        .list
        .iter()
        .filter(|s| !s.read && s.author.is_some())
        .map(|s| s.group.as_ref().map(|g| g.to_string()).or_else(|| s.author.clone()).unwrap_or_default())
        .collect();
    whose.sort();
    whose.dedup();
    whose.len() as u32
}

#[derive(Default, Clone)]
pub struct Args {
    /// Made-up chats in a scratch directory; never connects to Signal.
    pub demo: bool,
    pub data_dir: Option<PathBuf>,
    /// Start in the background (Desktop's "Start minimized to tray", used
    /// when opened at login).
    pub minimized: bool,
    /// A Signal link to open (`sgnl://`, `signalcaptcha://`, or an https
    /// signal.me, signal.group, signal.link or signal.art link), as the
    /// launcher entry passes them.
    pub link: Option<String>,
}

impl Args {
    fn parse() -> Result<Self, String> {
        Self::parse_from(std::env::args().skip(1))
    }

    fn parse_from(from: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut args = Self::default();
        let mut it = from.into_iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--demo" => args.demo = true,
                "--data-dir" => args.data_dir = Some(it.next().ok_or("--data-dir needs a directory")?.into()),
                "--minimized" => args.minimized = true,
                "-h" | "--help" => {
                    println!(
                        "langis-gui [--demo] [--data-dir DIR] [--minimized] [LINK]\n\n  --demo          made-up chats in a scratch directory, no network\n  --data-dir DIR  where the account lives (default ~/.local/share/langis-gui)\n  --minimized     start minimized\n  LINK            a Signal link to open (sgnl://, signalcaptcha://, signal.me,\n                  signal.group, signal.link, signal.art); a copy already\n                  running for the account opens it instead"
                    );
                    std::process::exit(0);
                }
                other if other.starts_with('-') => return Err(format!("unknown argument {other}")),
                // Desktop takes the first argument that's a Signal link
                // (`maybeGetIncomingSignalRoute`) and passes over the rest.
                link if langis_core::routes::parse(link).is_some() => {
                    if args.link.is_none() {
                        args.link = Some(link.to_owned());
                    }
                }
                other => eprintln!("ignoring {other}: not a Signal link"),
            }
        }
        Ok(args)
    }
}

/// Logging: the terminal at `RUST_LOG` (warnings by default), and, for a
/// real account, info and up in a file a day under `<data dir>/logs`
/// (three kept, as Desktop keeps three days), for the debug log.
fn init_logging(args: &Args) {
    use tracing_subscriber::{Layer, layer::SubscriberExt, util::SubscriberInitExt};
    let terminal = tracing_subscriber::fmt::layer()
        .with_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()));
    let file = (!args.demo)
        .then(|| {
            let data_dir = args.data_dir.clone().unwrap_or_else(app::default_data_dir);
            let dir = langis_core::debug_log::log_dir(&data_dir);
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).ok()?;
            }
            tracing_appender::rolling::Builder::new()
                .rotation(tracing_appender::rolling::Rotation::DAILY)
                .filename_prefix("langis-gui")
                .filename_suffix("log")
                .max_log_files(3)
                .build(&dir)
                .ok()
        })
        .flatten()
        .map(|writer| {
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(writer))
                .with_filter(tracing_subscriber::EnvFilter::new("info"))
        });
    tracing_subscriber::registry().with(terminal).with(file).init();
}

fn main() -> eframe::Result {
    limit_allocator();
    let args = match Args::parse() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    };
    init_logging(&args);
    // One copy per account: a running one takes the link (or just shows
    // its window), as Desktop's `second-instance` does.
    if !args.demo {
        let data_dir = args.data_dir.clone().unwrap_or_else(app::default_data_dir);
        let request = handoff::Request {
            url: args.link.clone(),
            token: std::env::var("XDG_ACTIVATION_TOKEN").ok().filter(|t| !t.is_empty()),
        };
        if handoff::send(&handoff::socket_for(&data_dir), &request).is_ok() {
            tracing::info!("handed over to the running copy");
            return Ok(());
        }
    }
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("langis")
        .with_app_id("langis")
        .with_inner_size([1100., 760.])
        .with_min_inner_size([300., 200.])
        .with_icon(window_icon());
    // The window as it was last time (Desktop's window config).
    if !args.demo
        && let Some(saved) = window_state::load(&args.data_dir.clone().unwrap_or_else(app::default_data_dir))
    {
        viewport = viewport.with_inner_size(saved.size).with_maximized(saved.maximized).with_fullscreen(saved.fullscreen);
        if let Some(pos) = saved.pos {
            viewport = viewport.with_position(pos);
        }
    }
    let options = eframe::NativeOptions { viewport, wgpu_options: gpu_options(), ..Default::default() };
    eframe::run_native("langis", options, Box::new(move |cc| Ok(Box::new(app::App::new(cc, args)))))
}

/// Keeps glibc from holding on to freed memory: it makes a pool per thread
/// (there are some 70), and after one large buffer is freed it serves the
/// next ones from those pools, where they leave holes. Two pools, and any
/// buffer from 256 KB on is mapped by itself and given back when freed.
fn limit_allocator() {
    // SAFETY: mallopt only sets the allocator's parameters, before any
    // other thread runs.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024);
    }
}

/// eframe's GPU setup, but memory taken in small blocks. By default wgpu
/// takes it 128 to 256 MB at a time and gives a block back only once it's
/// empty, so one icon could hold all of it.
fn gpu_options() -> eframe::egui_wgpu::WgpuConfiguration {
    let mut options = eframe::NativeOptions::default().wgpu_options;
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_setup {
        let device = setup.device_descriptor.clone();
        setup.device_descriptor = std::sync::Arc::new(move |adapter| eframe::wgpu::DeviceDescriptor {
            memory_hints: eframe::wgpu::MemoryHints::MemoryUsage,
            ..device(adapter)
        });
    }
    options
}

/// The window's icon (taskbars and launchers use the installed `langis`
/// theme icon, from the .desktop entry).
fn window_icon() -> std::sync::Arc<egui::IconData> {
    let png = include_bytes!("../assets/app/langis-256.png");
    let icon = image::load_from_memory_with_format(png, image::ImageFormat::Png).map(|image| image.into_rgba8());
    std::sync::Arc::new(match icon {
        Ok(rgba) => egui::IconData { width: rgba.width(), height: rgba.height(), rgba: rgba.into_raw() },
        Err(_) => egui::IconData::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::Args;

    fn parse(args: &[&str]) -> Result<Args, String> {
        Args::parse_from(args.iter().map(|a| a.to_string()))
    }

    #[test]
    fn takes_the_first_signal_link() {
        let args = parse(&["--data-dir", "/tmp/x", "sgnl://signal.group/#abc", "https://signal.me/#p/+14155550123"]).unwrap();
        assert_eq!(args.link.as_deref(), Some("sgnl://signal.group/#abc"));
        assert_eq!(args.data_dir.as_deref(), Some(std::path::Path::new("/tmp/x")));
        for link in [
            "https://signal.me/#p/+14155550123",
            "https://signal.link/call/#key=bcdf-ghkm",
            "signalcaptcha://signal-hcaptcha.abc",
            "sgnl://addstickers/?pack_id=00&pack_key=11",
        ] {
            assert_eq!(parse(&[link]).unwrap().link.as_deref(), Some(link), "{link}");
        }
    }

    #[test]
    fn passes_over_other_words_but_not_unknown_flags() {
        let args = parse(&["https://example.com/", "--minimized", "notes.txt"]).unwrap();
        assert!(args.link.is_none());
        assert!(args.minimized);
        assert!(parse(&["--nope"]).is_err());
        assert!(parse(&["--data-dir"]).is_err());
        assert!(parse(&[]).unwrap().link.is_none());
    }
}
