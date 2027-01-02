//! Renders the local inbound settings view to a PNG for visual review.
//!
//! Usage:
//! `cargo run -p xp-client-ui --example render_settings_snapshot -- <output.png> [light|dark]`

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use std::rc::Rc;
use xp_client::profile::ResourceProfile;
use xp_client::session::ClientSession;
use xp_client::session_view::LocalInboundView;
use xp_client_ui::{MainWindow, UiFilterState, apply_view_to_window};

struct HeadlessPlatform {
    window: Rc<MinimalSoftwareWindow>,
}

impl Platform for HeadlessPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }
}

fn main() {
    let output = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("XP_CLIENT_UI_SNAPSHOT_PATH").ok())
        .expect("usage: render_settings_snapshot <output.png> [light|dark]");
    let theme = std::env::args()
        .nth(2)
        .or_else(|| std::env::var("XP_CLIENT_UI_SNAPSHOT_THEME").ok())
        .unwrap_or_else(|| "light".to_owned());

    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    slint::platform::set_platform(Box::new(HeadlessPlatform {
        window: window.clone(),
    }))
    .expect("install headless Slint platform");

    let dir = std::env::temp_dir().join(format!("xp-client-ui-snapshot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let cfg_path = dir.join("config.json");
    let session = ClientSession::load_or_init(cfg_path, ResourceProfile::Soft).expect("session");
    let mut view = session.snapshot_view(false);
    view.connected = true;
    view.has_endpoints = true;
    view.theme_mode = theme;
    view.subscription_title = "XP 托管订阅".into();
    view.subscription_meta = "4 个节点 · 最近更新于 2 分钟前".into();
    view.allow_lan = true;
    view.local_inbounds = vec![
        LocalInboundView {
            key: "landing:🛬 香港 01".into(),
            label: "🛬 香港 01".into(),
            enabled: true,
            port_text: "17891".into(),
            available: true,
            status_text: "监听中".into(),
            status_tone: "ok".into(),
            error_text: String::new(),
            listening_addr: "0.0.0.0:17891".into(),
        },
        LocalInboundView {
            key: "landing:🛬 香港 02".into(),
            label: "🛬 香港 02".into(),
            enabled: true,
            port_text: "17892".into(),
            available: true,
            status_text: "监听中".into(),
            status_tone: "ok".into(),
            error_text: String::new(),
            listening_addr: "0.0.0.0:17892".into(),
        },
        LocalInboundView {
            key: "ap:ep-hk1".into(),
            label: "香港 01".into(),
            enabled: true,
            port_text: "17893".into(),
            available: true,
            status_text: "启动失败".into(),
            status_tone: "danger".into(),
            error_text: "端口不可用，可能已被占用".into(),
            listening_addr: String::new(),
        },
        LocalInboundView {
            key: "ap:ep-hk2".into(),
            label: "香港 02".into(),
            enabled: false,
            port_text: "17894".into(),
            available: true,
            status_text: "已关闭".into(),
            status_tone: "muted".into(),
            error_text: String::new(),
            listening_addr: String::new(),
        },
        LocalInboundView {
            key: "ap:ep-tokyo".into(),
            label: "东京 01".into(),
            enabled: false,
            port_text: String::new(),
            available: true,
            status_text: "已关闭".into(),
            status_tone: "muted".into(),
            error_text: String::new(),
            listening_addr: String::new(),
        },
    ];
    let win = MainWindow::new().expect("main window");
    let mut state = UiFilterState {
        initialized_screen: true,
        ..Default::default()
    };
    window.set_size(slint::PhysicalSize::new(396, 668));
    win.show().expect("show window");
    apply_view_to_window(&win, &view, &mut state);
    win.set_active_screen("settings".into());
    slint::platform::update_timers_and_animations();
    let width = 396u32;
    let height = 668u32;
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(width, height);
    window.request_redraw();
    let drawn = window.draw_if_needed(|renderer| {
        renderer.render(buffer.make_mut_slice(), width as usize);
    });
    assert!(drawn, "headless window must render");
    let pixels = buffer.as_bytes();
    let first = &pixels[..3];
    assert!(
        pixels.chunks_exact(3).any(|pixel| pixel != first),
        "rendered snapshot must not be blank"
    );
    let file = std::fs::File::create(&output).expect("create snapshot");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().expect("png header");
    writer.write_image_data(pixels).expect("png data");
    let _ = std::fs::remove_dir_all(&dir);
}
