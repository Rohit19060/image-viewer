mod app;
mod config;
mod db;
mod decode;
mod dupes;
mod metadata;
mod organizer;
mod profile;
mod scan;
mod shell;
mod thumbs;

use gpui::{App, AppContext, Application, Bounds, WindowBounds, WindowOptions, px, size};

fn main() {
    Application::new().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1280.0), px(800.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("Image Viewer".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_, cx| cx.new(|cx| app::ImageViewer::new(cx)),
        )
        .unwrap();
        cx.activate(true);
    });
}
