//! The "upload only what changed" step shared by the small per-pass uniform
//! buffers that keep a CPU copy (`BloomParams`, `AtmosphereParams`,
//! `SsrParams`, `VolumetricParams`).
//!
//! Each seeds its CPU copy at construction so the pass has sane values, but
//! the GPU buffer is created zeroed and nothing uploads the seed. Skipping a
//! write "because the bytes did not change" is therefore only right once
//! something has been uploaded: a configuration that equalled the seed was
//! never uploaded at all (bloom at threshold 1 / knee 0.5 / intensity 1 /
//! scatter 1 rendered with an intensity of 0; the default haze did not show).

/// Call after packing the new bytes into `raw`, with `prev` the bytes from
/// before the pack. Uploads unless the bytes are unchanged AND a previous
/// upload succeeded. If the upload fails, `raw` goes back to `prev` and
/// `uploaded` stays as it was, so the next frame sees a difference (or a
/// buffer never uploaded) and tries again.
pub(crate) fn upload_if_changed<const N: usize, E>(
    raw: &mut [u8; N],
    uploaded: &mut bool,
    prev: [u8; N],
    upload: impl FnOnce(&[u8]) -> Result<(), E>,
) -> Result<(), E> {
    if *raw == prev && *uploaded {
        return Ok(());
    }
    match upload(raw.as_slice()) {
        Ok(()) => {
            *uploaded = true;
            Ok(())
        }
        Err(err) => {
            *raw = prev;
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::upload_if_changed;
    use std::cell::Cell;

    /// One `write`: pack `new`, then the shared step. Returns whether the
    /// upload closure ran.
    fn write(
        raw: &mut [u8; 4],
        uploaded: &mut bool,
        new: [u8; 4],
        fail: bool,
    ) -> (bool, Result<(), ()>) {
        let prev = *raw;
        *raw = new;
        let ran = Cell::new(false);
        let result = upload_if_changed(raw, uploaded, prev, |bytes| {
            ran.set(true);
            assert_eq!(bytes, &new);
            if fail {
                Err(())
            } else {
                Ok(())
            }
        });
        (ran.get(), result)
    }

    #[test]
    fn the_first_write_uploads_even_when_it_equals_the_seed() {
        // The CPU copy is seeded; the GPU buffer holds zeros.
        let seed = [1, 2, 3, 4];
        let (mut raw, mut uploaded) = (seed, false);
        assert_eq!(write(&mut raw, &mut uploaded, seed, false), (true, Ok(())));
        assert!(uploaded);
        // From then on unchanged bytes are skipped and changed ones upload.
        assert_eq!(write(&mut raw, &mut uploaded, seed, false), (false, Ok(())));
        assert_eq!(
            write(&mut raw, &mut uploaded, [9, 2, 3, 4], false),
            (true, Ok(()))
        );
        assert_eq!(raw, [9, 2, 3, 4]);
        assert_eq!(
            write(&mut raw, &mut uploaded, [9, 2, 3, 4], false),
            (false, Ok(()))
        );
    }

    #[test]
    fn a_failed_upload_is_tried_again() {
        let seed = [1, 2, 3, 4];
        // Before anything was uploaded: the flag stays down, so even the
        // seed's own bytes are uploaded on the next write.
        let (mut raw, mut uploaded) = (seed, false);
        assert_eq!(write(&mut raw, &mut uploaded, seed, true), (true, Err(())));
        assert!(!uploaded);
        assert_eq!(write(&mut raw, &mut uploaded, seed, false), (true, Ok(())));
        assert!(uploaded);
        // After an upload: the CPU copy goes back to what the GPU holds, so
        // the same new bytes differ again next frame.
        let new = [7, 7, 7, 7];
        assert_eq!(write(&mut raw, &mut uploaded, new, true), (true, Err(())));
        assert_eq!(raw, seed);
        assert!(uploaded);
        assert_eq!(write(&mut raw, &mut uploaded, new, false), (true, Ok(())));
        assert_eq!(raw, new);
    }
}
