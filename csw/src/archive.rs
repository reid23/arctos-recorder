//! A recording as a tar archive, streamed as it is read. Each camera's
//! file of a long session passes 8 GiB within minutes, so sizes that big
//! take GNU tar's binary form, which every common tar reads.

use std::path::{Path, PathBuf};

use anyhow::Result;
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use tokio_util::io::ReaderStream;

const BLOCK: u64 = 512;
/// The largest size ustar's 11 octal digits hold.
const OCTAL_SIZE_LIMIT: u64 = 0o77777777777;

/// A file going into an archive.
pub struct Entry {
    pub path: PathBuf,
    /// Its name in the archive.
    pub name: String,
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub modified: u64,
}

/// Every file under `dir`, named `<prefix>/<path under dir>`, in order.
pub fn entries(dir: &Path, prefix: &str) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut names: Vec<_> = std::fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
    names.sort_by_key(|entry| entry.file_name());
    for entry in names {
        let name = format!("{prefix}/{}", entry.file_name().to_string_lossy());
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            entries.extend(self::entries(&entry.path(), &name)?);
        } else {
            entries.push(Entry {
                path: entry.path(),
                name,
                size: metadata.len(),
                modified: metadata
                    .modified()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| since.as_secs()),
            });
        }
    }
    Ok(entries)
}

/// Bytes of the archive of `entries`.
pub fn size(entries: &[Entry]) -> u64 {
    entries.iter().map(|entry| BLOCK + entry.size.div_ceil(BLOCK) * BLOCK).sum::<u64>() + 2 * BLOCK
}

/// The archive of `entries`, read as it goes. A file that has changed size
/// since it was listed ends it with an error.
pub fn stream(entries: Vec<Entry>) -> impl Stream<Item = std::io::Result<Bytes>> {
    let files = stream::iter(entries).flat_map(|entry| {
        let header = stream::once(async move {
            let file = tokio::fs::File::open(&entry.path).await?;
            if file.metadata().await?.len() != entry.size {
                return Err(std::io::Error::other(format!("{} changed while being archived", entry.name)));
            }
            Ok((header(&entry), file, entry.size))
        });
        header
            .map(|opened| match opened {
                Ok((header, file, size)) => {
                    let padding = (size.div_ceil(BLOCK) * BLOCK - size) as usize;
                    stream::once(async move { Ok(Bytes::from(header.to_vec())) })
                        .chain(ReaderStream::new(tokio::io::AsyncReadExt::take(file, size)))
                        .chain(stream::once(async move { Ok(Bytes::from(vec![0; padding])) }))
                        .boxed()
                }
                Err(error) => stream::once(async move { Err(error) }).boxed(),
            })
            .flatten()
    });
    files.chain(stream::once(async { Ok(Bytes::from(vec![0; 2 * BLOCK as usize])) }))
}

/// A ustar header for `entry`, with its size in GNU tar's binary form if
/// it is too big for octal.
fn header(entry: &Entry) -> [u8; BLOCK as usize] {
    let mut header = [0u8; BLOCK as usize];
    let name = entry.name.as_bytes();
    header[..name.len().min(100)].copy_from_slice(&name[..name.len().min(100)]);
    octal(&mut header[100..108], 0o644);
    octal(&mut header[108..116], 0);
    octal(&mut header[116..124], 0);
    if entry.size <= OCTAL_SIZE_LIMIT {
        octal(&mut header[124..136], entry.size);
    } else {
        header[124] = 0x80;
        header[128..136].copy_from_slice(&entry.size.to_be_bytes());
    }
    octal(&mut header[136..148], entry.modified);
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    // The checksum is taken with its own field as spaces.
    header[148..156].fill(b' ');
    let checksum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
    octal(&mut header[148..155], u64::from(checksum));
    header[155] = b' ';
    header
}

/// Writes `value` into `field` as zero-padded octal ending in a NUL.
fn octal(field: &mut [u8], value: u64) {
    let digits = format!("{value:0width$o}", width = field.len() - 1);
    field[..digits.len()].copy_from_slice(digits.as_bytes());
    field[digits.len()] = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tar_reads_the_archive_back() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("csw-archive-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("session/1000"))?;
        std::fs::write(dir.join("session/left.mjpeg"), vec![7u8; 1000])?;
        std::fs::write(dir.join("session/1000/audio.pcm"), b"sound")?;
        std::fs::write(dir.join("session/session.json"), b"{}")?;

        let entries = entries(&dir.join("session"), "ar-1-20261215-182425")?;
        let expected = size(&entries);
        let mut archive = Vec::new();
        let mut stream = std::pin::pin!(stream(entries));
        while let Some(chunk) = stream.next().await {
            archive.extend_from_slice(&chunk?);
        }
        assert_eq!(archive.len() as u64, expected);

        std::fs::write(dir.join("archive.tar"), &archive)?;
        let out = dir.join("out");
        std::fs::create_dir_all(&out)?;
        let status = std::process::Command::new("tar")
            .arg("-xf")
            .arg(dir.join("archive.tar"))
            .arg("-C")
            .arg(&out)
            .status()?;
        assert!(status.success());
        let unpacked = out.join("ar-1-20261215-182425");
        assert_eq!(std::fs::read(unpacked.join("left.mjpeg"))?, vec![7u8; 1000]);
        assert_eq!(std::fs::read(unpacked.join("1000/audio.pcm"))?, b"sound");
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn a_size_too_big_for_octal_is_binary() {
        let entry = Entry {
            path: PathBuf::new(),
            name: "big".to_owned(),
            size: 20 << 30,
            modified: 0,
        };
        let header = header(&entry);
        assert_eq!(header[124], 0x80);
        assert_eq!(u64::from_be_bytes(header[128..136].try_into().unwrap()), 20 << 30);
    }
}
