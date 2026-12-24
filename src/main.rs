mod browser;
mod github;
mod references;
mod symbols;
mod syntax;

use std::{env, io, path::PathBuf};

use clap::Parser;
use gpui::{Bounds, QuitMode, TitlebarOptions, WindowBounds, WindowOptions, prelude::*, px, size};

use browser::FileBrowser;

#[derive(Parser)]
struct Args {
    /// Folder to browse. Defaults to the launch directory.
    #[arg(long, value_name = "PATH")]
    cwd: Option<PathBuf>,
}

fn main() -> io::Result<()> {
    let cwd = match Args::parse().cwd {
        Some(cwd) => cwd,
        None => env::current_dir()?,
    };

    gpui_platform::application()
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                "ctrl-p",
                crate::browser::OpenFilePicker,
                None,
            )]);
            #[cfg(target_os = "macos")]
            cx.bind_keys([gpui::KeyBinding::new(
                "cmd-p",
                crate::browser::OpenFilePicker,
                None,
            )]);
            let bounds = Bounds::centered(None, size(px(800.), px(600.)), cx);
            let window = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Scope".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| FileBrowser::new(cwd, window, cx)),
            );
            cx.spawn(async move |cx| match window.await {
                Ok(_) => cx.update(|cx| cx.activate(true)),
                Err(error) => {
                    eprintln!("Failed to open the Scope window: {error:#}");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });

    Ok(())
}
