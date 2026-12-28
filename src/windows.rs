use super::*;
use arboard::{Clipboard, ImageData};
use image::{ImageEncoder, codecs::png::PngEncoder};
use windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber;

/// A counter, not a content hash: deliberately copying the same text again is valid.
fn sequence() -> u32 {
    // SAFETY: this Win32 query takes no pointers and requires no open clipboard.
    unsafe { GetClipboardSequenceNumber() }
}

/// Prefer the image representation when an application also supplies a caption.
fn capture(clipboard: &mut Clipboard) -> Result<Clip> {
    if let Ok(image) = clipboard.get_image() {
        let mut png = Vec::new();
        PngEncoder::new(&mut png).write_image(
            &image.bytes,
            image.width.try_into()?,
            image.height.try_into()?,
            image::ExtendedColorType::Rgba8,
        )?;
        Clip::new(2, png)
    } else {
        Clip::new(1, clipboard.get_text()?.into_bytes())
    }
}

/// Restrict decoded dimensions as compressed frames alone do not bound pixel memory.
fn apply(clipboard: &mut Clipboard, clip: &Clip) -> Result<()> {
    if clip.kind == 1 {
        clipboard.set_text(std::str::from_utf8(&clip.data)?)?;
    } else {
        let mut reader = image::ImageReader::with_format(
            std::io::Cursor::new(&*clip.data),
            image::ImageFormat::Png,
        );
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(16384);
        limits.max_image_height = Some(16384);
        limits.max_alloc = Some(128 << 20);
        reader.limits(limits);
        let image = reader.decode()?.into_rgba8();
        clipboard.set_image(ImageData {
            width: image.width() as usize,
            height: image.height() as usize,
            bytes: image.into_raw().into(),
        })?;
    }
    Ok(())
}

/// Keep native clipboard ownership and PNG work off the network runtime.
pub(super) async fn desktop(local: Publisher, mut remote: Changes) -> Result<()> {
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut clipboard = Clipboard::new()?;
        let mut seen = sequence();
        while !local.is_closed() {
            if remote.has_changed()? {
                let next = remote.borrow_and_update().clone();
                if let Some(clip) = next {
                    if apply(&mut clipboard, &clip).is_ok() {
                        // Acknowledge our own write before polling for external writes.
                        seen = sequence();
                    } else {
                        eprintln!("clipboard write failed");
                    }
                }
            }
            let revision = sequence();
            if revision != seen {
                seen = revision;
                if let Ok(clip) = capture(&mut clipboard) {
                    if revision == sequence() {
                        local.send_replace(Some(clip));
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    })
    .await?
}
