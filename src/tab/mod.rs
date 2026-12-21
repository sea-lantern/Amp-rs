//! Tab Player: a separate WebView2 window that renders and plays guitar tabs with
//! alphaTab (bundled, works offline). The tab plays on its own tempo with alphaTab's
//! synthesizer; the notes of the beat being played are sent back so the Note View
//! fretboard can show where to fret them.
//!
//! Runs on its own thread with its own `tao` event loop, independent of the YouTube
//! player window and of the real-time audio threads.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;

use anyhow::{Result, anyhow};
use serde::Deserialize;
use tracing::{error, info, warn};

/// The page hosting alphaTab and the transport toolbar.
const TAB_PLAYER_HTML: &str = include_str!("../../resources/tab_player.html");
/// alphaTab 1.9.0 (MPL-2.0), its Bravura music font (OFL) and the Sonivox
/// soundfont (Apache-2.0), served from memory so the window works offline.
const ALPHATAB_JS: &[u8] = include_bytes!("../../resources/alphatab/alphaTab.min.js");
const BRAVURA_WOFF2: &[u8] = include_bytes!("../../resources/alphatab/font/Bravura.woff2");
const SONIVOX_SF3: &[u8] = include_bytes!("../../resources/alphatab/soundfont/sonivox.sf3");

const PROTOCOL: &str = "amptab";
const DEFAULT_WIDTH: u32 = 1000;
const DEFAULT_HEIGHT: u32 = 720;
const MIN_WIDTH: u32 = 560;
const MIN_HEIGHT: u32 = 360;

/// One note of the beat currently played, in guitarist numbering (string 1 = highest).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct TabNote {
    #[serde(rename = "s")]
    pub string: u8,
    #[serde(rename = "f")]
    pub fret: u8,
    /// Sounding pitch (MIDI), already including the tab's tuning and capo.
    #[serde(rename = "m")]
    pub midi: i32,
}

/// How the file is handed to alphaTab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabFileKind {
    /// alphaTex text (`api.tex`).
    AlphaTex,
    /// Guitar Pro 3-8 / MusicXML / Capella bytes (`api.load`).
    Binary,
}

impl TabFileKind {
    pub fn from_path(path: &Path) -> Self {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("atex" | "alphatex" | "tex" | "txt") => Self::AlphaTex,
            _ => Self::Binary,
        }
    }
}

/// File extensions offered in the "Load Tab" dialog.
pub const TAB_FILE_EXTENSIONS: &[&str] = &[
    "atex", "alphatex", "gp", "gp3", "gp4", "gp5", "gpx", "xml", "musicxml", "mxl", "capx",
];

#[derive(Debug, Clone)]
pub enum TabEvent {
    /// The page finished loading and can accept `Load` commands.
    PageReady,
    WindowOpened,
    WindowClosed,
    Loaded {
        title: String,
        bars: usize,
        /// MIDI of each open string, highest string first.
        tuning: Vec<i32>,
    },
    Notes(Vec<TabNote>),
    PlayState {
        playing: bool,
        /// Playback returned to the start (not just paused).
        stopped: bool,
    },
    Error(String),
}

#[derive(Debug, Clone)]
pub enum TabCommand {
    Show,
    Load {
        kind: TabFileKind,
        name: String,
        data: Vec<u8>,
    },
    Clear,
    Shutdown,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum IpcMessage {
    PageReady,
    TabLoaded {
        #[serde(default)]
        title: String,
        #[serde(default)]
        bars: usize,
        #[serde(default)]
        tuning: Vec<i32>,
    },
    TabNotes {
        #[serde(default)]
        notes: Vec<TabNote>,
    },
    TabState {
        playing: bool,
        #[serde(default)]
        stopped: bool,
    },
    TabError {
        message: String,
    },
}

/// Standard base64 (RFC 4648) for passing file bytes into the page.
pub fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn command_to_js(cmd: &TabCommand) -> Option<String> {
    match cmd {
        TabCommand::Load { kind, name, data } => {
            let kind = match kind {
                TabFileKind::AlphaTex => "tex",
                TabFileKind::Binary => "binary",
            };
            let name = serde_json::to_string(name).ok()?;
            Some(format!(
                "window.ampTab && window.ampTab.load(\"{kind}\", \"{}\", {name});",
                base64_encode(data)
            ))
        }
        TabCommand::Clear => Some("window.ampTab && window.ampTab.clear();".to_string()),
        TabCommand::Show | TabCommand::Shutdown => None,
    }
}

/// Serves the page and the bundled alphaTab assets.
fn asset_for_path(path: &str) -> Option<(&'static str, &'static [u8])> {
    match path {
        "/" | "/index.html" => Some(("text/html; charset=utf-8", TAB_PLAYER_HTML.as_bytes())),
        "/alphatab/alphaTab.min.js" => Some(("text/javascript; charset=utf-8", ALPHATAB_JS)),
        "/alphatab/font/Bravura.woff2" => Some(("font/woff2", BRAVURA_WOFF2)),
        "/alphatab/soundfont/sonivox.sf3" => Some(("application/octet-stream", SONIVOX_SF3)),
        _ => None,
    }
}

fn webview_user_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(|local| PathBuf::from(local).join("Amp-rs").join("WebView2-Tab"))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Handle to the lazily-spawned Tab Player window.
pub struct TabWebViewHost {
    proxy: tao::event_loop::EventLoopProxy<TabCommand>,
    event_rx: Receiver<TabEvent>,
    thread: Option<JoinHandle<()>>,
}

impl TabWebViewHost {
    pub fn spawn() -> Result<Self> {
        let (event_tx, event_rx) = mpsc::channel::<TabEvent>();
        let (init_tx, init_rx) =
            mpsc::sync_channel::<Result<tao::event_loop::EventLoopProxy<TabCommand>>>(1);
        let thread = std::thread::Builder::new()
            .name("amp-rs-tab-webview".to_string())
            .spawn(move || run_tab_thread(init_tx, event_tx))
            .map_err(|err| anyhow!("Failed to spawn Tab Player thread: {err}"))?;
        let proxy = init_rx
            .recv()
            .map_err(|_| anyhow!("Tab Player thread exited before initializing"))??;
        Ok(Self {
            proxy,
            event_rx,
            thread: Some(thread),
        })
    }

    pub fn send(&self, cmd: TabCommand) -> bool {
        self.proxy.send_event(cmd).is_ok()
    }

    pub fn drain_events(&self) -> Vec<TabEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    pub fn shutdown(&mut self) {
        let _ = self.proxy.send_event(TabCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for TabWebViewHost {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(windows)]
fn build_event_loop() -> tao::event_loop::EventLoop<TabCommand> {
    use tao::platform::windows::EventLoopBuilderExtWindows;
    tao::event_loop::EventLoopBuilder::<TabCommand>::with_user_event()
        .with_any_thread(true)
        .build()
}

#[cfg(not(windows))]
fn build_event_loop() -> tao::event_loop::EventLoop<TabCommand> {
    tao::event_loop::EventLoopBuilder::<TabCommand>::with_user_event().build()
}

fn run_tab_thread(
    init_tx: mpsc::SyncSender<Result<tao::event_loop::EventLoopProxy<TabCommand>>>,
    event_tx: Sender<TabEvent>,
) {
    use tao::dpi::LogicalSize;
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::ControlFlow;
    #[cfg(windows)]
    use tao::platform::windows::WindowBuilderExtWindows;
    use tao::window::WindowBuilder;
    #[cfg(windows)]
    use wry::WebViewBuilderExtWindows;
    use wry::{WebContext, WebViewBuilder};

    info!("Initializing Tab Player WebView2 thread");
    let event_loop = build_event_loop();
    let proxy = event_loop.create_proxy();

    let window_builder = WindowBuilder::new()
        .with_title("Amp-rs — Tab Player")
        .with_inner_size(LogicalSize::new(DEFAULT_WIDTH, DEFAULT_HEIGHT))
        .with_min_inner_size(LogicalSize::new(MIN_WIDTH, MIN_HEIGHT))
        .with_visible(true);
    // Own window class so tao never collides with eframe/winit or the YouTube window.
    #[cfg(windows)]
    let window_builder = window_builder.with_window_classname("AmpRsTabPlayerWindow");

    let window = match window_builder.build(&event_loop) {
        Ok(w) => w,
        Err(err) => {
            error!(error = %err, "Failed to create Tab Player window");
            let _ = init_tx.send(Err(anyhow!("Failed to create Tab Player window: {err}")));
            return;
        }
    };

    let mut web_context = WebContext::new(webview_user_data_dir());
    let ipc_tx = event_tx.clone();

    let builder = WebViewBuilder::new_with_web_context(&mut web_context).with_custom_protocol(
        PROTOCOL.into(),
        |_id, request| {
            let path = request.uri().path().to_string();
            match asset_for_path(&path) {
                Some((mime, body)) => wry::http::Response::builder()
                    .status(200)
                    .header(wry::http::header::CONTENT_TYPE, mime)
                    .body(Cow::Borrowed(body))
                    .unwrap_or_else(|_| wry::http::Response::new(Cow::Borrowed(body))),
                None => wry::http::Response::builder()
                    .status(404)
                    .body(Cow::Borrowed(&b""[..]))
                    .unwrap_or_else(|_| wry::http::Response::new(Cow::Borrowed(&b""[..]))),
            }
        },
    );
    #[cfg(windows)]
    let builder = builder.with_https_scheme(true);
    let webview = match builder
        .with_autoplay(true)
        .with_ipc_handler(
            move |request| match serde_json::from_str::<IpcMessage>(request.body()) {
                Ok(IpcMessage::PageReady) => {
                    let _ = ipc_tx.send(TabEvent::PageReady);
                }
                Ok(IpcMessage::TabLoaded {
                    title,
                    bars,
                    tuning,
                }) => {
                    let _ = ipc_tx.send(TabEvent::Loaded {
                        title,
                        bars,
                        tuning,
                    });
                }
                Ok(IpcMessage::TabNotes { notes }) => {
                    let notes = notes
                        .into_iter()
                        .filter(|n| (1..=8).contains(&n.string) && n.fret <= 36)
                        .collect();
                    let _ = ipc_tx.send(TabEvent::Notes(notes));
                }
                Ok(IpcMessage::TabState { playing, stopped }) => {
                    let _ = ipc_tx.send(TabEvent::PlayState { playing, stopped });
                }
                Ok(IpcMessage::TabError { message }) => {
                    let _ = ipc_tx.send(TabEvent::Error(message));
                }
                Err(err) => warn!(error = %err, "Ignored malformed Tab Player IPC payload"),
            },
        )
        .with_url(format!("https://{PROTOCOL}.localhost/index.html"))
        .build(&window)
    {
        Ok(wv) => wv,
        Err(err) => {
            let _ = init_tx.send(Err(anyhow!(
                "Failed to initialize WebView2 for the Tab Player: {err}"
            )));
            return;
        }
    };

    let _ = event_tx.send(TabEvent::WindowOpened);
    if init_tx.send(Ok(proxy)).is_err() {
        return;
    }

    let mut webview_opt = Some(webview);
    let mut window_opt = Some(window);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                // Closing only hides the window; stop playback so nothing plays unseen.
                if let Some(ref wv) = webview_opt {
                    let _ = wv.evaluate_script("window.ampTab && window.ampTab.stop();");
                }
                if let Some(ref win) = window_opt {
                    win.set_visible(false);
                }
                let _ = event_tx.send(TabEvent::WindowClosed);
            }
            Event::UserEvent(cmd) => match cmd {
                TabCommand::Show => {
                    if let Some(ref win) = window_opt {
                        win.set_visible(true);
                        win.set_focus();
                    }
                    let _ = event_tx.send(TabEvent::WindowOpened);
                }
                TabCommand::Shutdown => {
                    if let Some(ref wv) = webview_opt {
                        let _ = wv.evaluate_script("window.ampTab && window.ampTab.stop();");
                    }
                    webview_opt.take();
                    window_opt.take();
                    *control_flow = ControlFlow::Exit;
                }
                other => {
                    if let Some(js) = command_to_js(&other)
                        && let Some(ref wv) = webview_opt
                        && let Err(err) = wv.evaluate_script(&js)
                    {
                        error!(error = %err, "Failed to evaluate Tab Player script");
                        let _ = event_tx
                            .send(TabEvent::Error(format!("Tab Player script error: {err}")));
                    }
                }
            },
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        let cases = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (input, want) in cases {
            assert_eq!(base64_encode(input.as_bytes()), want);
        }
        assert_eq!(base64_encode(&[0xff, 0xfe, 0x00]), "//4A");
    }

    #[test]
    fn file_kind_by_extension() {
        assert_eq!(
            TabFileKind::from_path(Path::new("Rubato.atex")),
            TabFileKind::AlphaTex
        );
        assert_eq!(
            TabFileKind::from_path(Path::new("song.GP5")),
            TabFileKind::Binary
        );
        assert_eq!(
            TabFileKind::from_path(Path::new("song.musicxml")),
            TabFileKind::Binary
        );
    }

    #[test]
    fn serves_bundled_assets_and_404s_the_rest() {
        assert!(asset_for_path("/index.html").is_some());
        assert!(asset_for_path("/alphatab/alphaTab.min.js").is_some());
        assert!(asset_for_path("/alphatab/font/Bravura.woff2").is_some());
        assert!(asset_for_path("/alphatab/soundfont/sonivox.sf3").is_some());
        assert!(asset_for_path("/favicon.ico").is_none());
        assert!(TAB_PLAYER_HTML.contains("useWorkers: false"));
        assert!(TAB_PLAYER_HTML.contains("page_ready"));
    }

    #[test]
    fn load_command_embeds_json_escaped_name() {
        let js = command_to_js(&TabCommand::Load {
            kind: TabFileKind::AlphaTex,
            name: "a\"b".into(),
            data: b"foo".to_vec(),
        })
        .unwrap();
        assert!(js.contains("load(\"tex\", \"Zm9v\", \"a\\\"b\")"));
    }

    #[test]
    fn ipc_notes_parse() {
        let msg: IpcMessage =
            serde_json::from_str(r#"{"type":"tab_notes","notes":[{"s":3,"f":4,"m":58}]}"#).unwrap();
        match msg {
            IpcMessage::TabNotes { notes } => assert_eq!(
                notes,
                vec![TabNote {
                    string: 3,
                    fret: 4,
                    midi: 58
                }]
            ),
            other => panic!("{other:?}"),
        }
    }
}
