//! Windows desktop integration: Explorer, `webbrowser`, WinRT toasts, and `arboard`.

use std::path::Path;

use crate::decode::{self, Refusal};
use crate::ipc::{PasteFailure, Pasted};

use super::decoded;

pub(super) fn init() {
    if let Err(error) = crate::toast::register() {
        tracing::warn!(%error, "notifications won't show");
    }
}

pub(super) fn finds_windows() -> bool {
    false
}

/// Opens a folder in Explorer.
pub(super) async fn open_folder(folder: &Path) -> Result<(), String> {
    let shown = folder.display();
    if !folder.is_dir() {
        return Err(format!("couldn't open {shown}: it isn't a folder"));
    }
    let mut quoted = std::ffi::OsString::from("\"");
    quoted.push(folder);
    quoted.push("\"");
    let mut command = std::process::Command::new("explorer");
    std::os::windows::process::CommandExt::raw_arg(&mut command, quoted);
    command
        .spawn()
        .map(drop)
        .map_err(|error| format!("couldn't open {shown}: {error}"))
}

/// Opens a link checked to be a web page's or mail with the program Windows opens it with.
pub(super) async fn open_web_link(link: &str) -> Result<(), String> {
    webbrowser::open(link).map_err(|error| format!("couldn't open {link}: {error}"))
}

/// Shows a notification as a toast.
pub(super) async fn notify(summary: &str, body: &str) -> Result<(), crate::toast::Error> {
    crate::toast::show(summary, body)
}

/// Returns the PNG on the clipboard as the program that copied it wrote it, or `None` if it offers
/// no PNG.
fn clipboard_png() -> Result<Option<Vec<u8>>, PasteFailure> {
    // Another program may hold the clipboard open for a moment.
    const OPEN_ATTEMPTS: usize = 10;
    let failure = |error: clipboard_win::ErrorCode| PasteFailure::Clipboard(error.to_string());
    let format = clipboard_win::register_format("PNG")
        .ok_or_else(|| PasteFailure::Clipboard(std::io::Error::last_os_error().to_string()))?
        .get();
    let _open = clipboard_win::Clipboard::new_attempts(OPEN_ATTEMPTS).map_err(failure)?;
    if !clipboard_win::is_format_avail(format) {
        return Ok(None);
    }
    if clipboard_win::raw::size(format).is_some_and(|size| size.get() > decode::MAX_INPUT_BYTES) {
        return Err(PasteFailure::Refused(Refusal::TooManyBytes));
    }
    let mut png = Vec::new();
    clipboard_win::raw::get_vec(format, &mut png).map_err(failure)?;
    Ok(Some(png))
}

/// Has the helper decode the clipboard's image. A PNG goes to it undecoded: `arboard` would decode
/// it here, outside the sandbox. Only a bitmap, offered without a PNG, is read here.
pub(super) async fn paste_image() -> Pasted {
    if let Some(png) = clipboard_png()? {
        return decoded(&png).await;
    }
    let clipboard_failure = |error: arboard::Error| {
        if matches!(error, arboard::Error::ContentNotAvailable) {
            PasteFailure::NoImage
        } else {
            PasteFailure::Clipboard(error.to_string())
        }
    };
    let pixels = arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.get_image())
        .map_err(clipboard_failure)?;
    let (Ok(width), Ok(height)) = (u32::try_from(pixels.width), u32::try_from(pixels.height))
    else {
        return Err(PasteFailure::Refused(Refusal::TooLarge));
    };
    let image =
        image::RgbaImage::from_raw(width, height, pixels.bytes.into_owned()).ok_or_else(|| {
            PasteFailure::Clipboard("the clipboard's image doesn't hold together".to_owned())
        })?;
    let mut png = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|error| PasteFailure::Clipboard(error.to_string()))?;
    let bytes = png.into_inner();
    if bytes.len() > decode::MAX_INPUT_BYTES {
        return Err(PasteFailure::Refused(Refusal::TooManyBytes));
    }
    decoded(&bytes).await
}
