use super::*;
use arboard::{Clipboard, ImageData};
use image::{ImageEncoder, codecs::png::PngEncoder};
use windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber;

/// A counter, not a content hash: deliberately copying the same text again is valid.
fn sequence() -> u32 {
    // SAFETY: this Win32 query takes no pointers and requires no open clipboard.
    unsafe { GetClipboardSequenceNumber() }
}

/// Retry only transient ownership conflicts. Never overwrite a newer local
/// copy or apply an obsolete remote update after waiting for another app.
fn retry<T>(
    mut current: impl FnMut() -> bool,
    mut action: impl FnMut() -> Result<T>,
) -> Result<Option<T>> {
    let mut delays = [15, 30, 60, 120].into_iter();
    while current() {
        match action() {
            Ok(value) => return Ok(Some(value)),
            Err(e)
                if matches!(
                    e.downcast_ref::<arboard::Error>(),
                    Some(arboard::Error::ClipboardOccupied)
                ) =>
            {
                let Some(ms) = delays.next() else {
                    return Err(e);
                };
                std::thread::sleep(Duration::from_millis(ms));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

/// Read exactly one permitted representation, without an implicit fallback.
fn read_format(clipboard: &mut Clipboard, kind: u8) -> Result<Vec<u8>> {
    if kind == 1 {
        return Ok(clipboard.get_text()?.into_bytes());
    }
    ensure!(kind == 2, "unknown clipboard format");
    let image = clipboard.get_image()?;
    let mut png = Vec::new();
    PngEncoder::new(&mut png).write_image(
        &image.bytes,
        image.width.try_into()?,
        image.height.try_into()?,
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(png)
}

/// Restrict decoded dimensions as compressed frames alone do not bound pixel memory.
fn apply(
    clipboard: &mut Clipboard,
    clip: &Clip,
    current: impl FnMut() -> bool,
) -> Result<Option<()>> {
    if clip.kind == 1 {
        let text = std::str::from_utf8(&clip.data)?;
        retry(current, || Ok(clipboard.set_text(text)?))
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
        retry(current, || {
            Ok(clipboard.set_image(ImageData {
                width: image.width() as usize,
                height: image.height() as usize,
                bytes: image.as_raw().as_slice().into(),
            })?)
        })
    }
}

/// Keep native clipboard ownership and PNG work off the network runtime.
pub(super) async fn desktop(local: Publisher, mut remote: Changes, send: u8) -> Result<()> {
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut clipboard = Clipboard::new()?;
        // Receive-only sessions only need a revision during an incoming write.
        let mut seen = (send != 0).then(sequence);
        while !local.is_closed() {
            if remote.has_changed()? {
                let next = remote.borrow_and_update().clone();
                if let Some(clip) = next {
                    let revision = seen.unwrap_or_else(sequence);
                    match apply(&mut clipboard, &clip, || {
                        sequence() == revision && matches!(remote.has_changed(), Ok(false))
                    }) {
                        // Acknowledge our own write before polling for external writes.
                        Ok(Some(())) => seen = (send != 0).then(sequence),
                        Ok(None) => {}
                        Err(_) => eprintln!("clipboard write failed"),
                    }
                }
            }
            if let Some(seen) = &mut seen {
                let revision = sequence();
                if revision != *seen {
                    let result = retry(
                        || sequence() == revision,
                        || Clip::capture_windows(send, |kind| read_format(&mut clipboard, kind)),
                    );
                    if revision == sequence() {
                        *seen = revision;
                        if let Ok(Some(Some(clip))) = result {
                            local.send_replace(Some(clip));
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_clipboard_is_retried_without_touching_real_content() {
        let mut calls = 0;
        let value = retry(
            || true,
            || {
                calls += 1;
                if calls == 1 {
                    return Err(arboard::Error::ClipboardOccupied.into());
                }
                Ok(42)
            },
        )
        .unwrap();
        assert_eq!(value, Some(42));
        assert_eq!(calls, 2);
    }

    #[test]
    fn busy_image_retries_before_text_fallback() {
        let mut reads = Vec::new();
        let result = retry(
            || true,
            || {
                Clip::capture_windows(3, |kind| {
                    reads.push(kind);
                    if reads.len() == 1 {
                        return Err(arboard::Error::ClipboardOccupied.into());
                    }
                    Ok(b"\x89PNG\r\n\x1a\n".to_vec())
                })
            },
        )
        .unwrap()
        .flatten()
        .unwrap();
        assert_eq!(result.kind, 2);
        assert_eq!(reads, [2, 2]);
    }

    #[test]
    fn newer_revision_cancels_a_pending_write() {
        let current = std::cell::Cell::new(true);
        let value = retry::<()>(
            || current.get(),
            || {
                assert!(current.replace(false));
                Err(arboard::Error::ClipboardOccupied.into())
            },
        )
        .unwrap();
        assert_eq!(value, None);
    }
}
