// Remote compute — artifact bundle helpers (docs/plans/remote-compute.md).
//
// One zip carries everything the helper produced for a video:
//   hls/{video_id}/playlist.m3u8
//   hls/{video_id}/seg_*.ts
//   thumbnails/{video_id}.jpg
//   audio/{video_id}.m4a        (optional)
//
// The helper (a remote machine) creates the bundle; the NAS unpacks it and
// writes the paths into the DB. Entries are validated on unpack (no absolute
// paths, no ".." traversals, bounded size/count) so a corrupted or hostile
// bundle cannot land files outside the data dir.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::Result;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

/// Entry caps/budget for a bundle. 1080p 10-minute video produces ~50–300
/// segments plus playlist/thumbnail/audio.
pub const MAX_ENTRY_COUNT: usize = 600;
pub const MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB

/// Create a zip of the given HLS dir + thumbnail (+ optional audio file),
/// using the exact layout the NAS expects. Returns the zip bytes.
pub fn create_artifact_zip(
    hls_dir: &Path,
    video_id: u64,
    thumbnail_path: Option<&Path>,
    audio_path: Option<&Path>,
) -> Result<Vec<u8>> {
    let mut writer = ZipWriter::new(std::io::Cursor::new(Vec::<u8>::new()));
    let options = SimpleFileOptions::default();

    // HLS dir — deterministic order for reproducible blobs.
    let mut entries: Vec<PathBuf> = Vec::new();
    for e in std::fs::read_dir(hls_dir)? {
        let e = e?;
        let p = e.path();
        if p.is_file() {
            entries.push(p);
        }
    }
    entries.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap());

    for path in &entries {
        let name = format!("hls/{}/{}", video_id, path.file_name().unwrap().to_string_lossy());
        let bytes = std::fs::read(path)?;
        writer.start_file(&name, options.clone())?;
        std::io::Write::write_all(&mut writer, &bytes)?;
    }

    if let Some(thumb) = thumbnail_path {
        if thumb.exists() {
            let name = format!("thumbnails/{video_id}.jpg");
            let bytes = std::fs::read(thumb)?;
            writer.start_file(&name, options.clone())?;
            std::io::Write::write_all(&mut writer, &bytes)?;
        }
    }

    if let Some(audio) = audio_path {
        if audio.exists() {
            let name = format!("audio/{video_id}.m4a");
            let bytes = std::fs::read(audio)?;
            writer.start_file(&name, options.clone())?;
            std::io::Write::write_all(&mut writer, &bytes)?;
        }
    }

    let bytes = writer.finish()?.into_inner();
    Ok(bytes)
}

/// Exact layout enforced on unpack. `rel` is used for extraction and for the
/// relative paths written to the DB.
struct EntrySpec {
    rel: String,
    kind: EntryKind,
}

#[derive(Clone, Copy)]
enum EntryKind {
    HlS,
    Thumbnail,
    Audio,
}

/// Reject paths that escape the data dir or have ".." segments. The shape is
/// checked against the expected layout for the given video id.
fn validate_entry_path(entry: &str, video_id: u64) -> Result<EntrySpec> {
    if entry.is_empty() {
        return Err(anyhow::anyhow!("empty entry"));
    }
    if entry.starts_with('/') || entry.starts_with('\\') {
        return Err(anyhow::anyhow!("absolute path in bundle: {entry}"));
    }
    if entry.contains('\\') {
        return Err(anyhow::anyhow!("backslash in entry path: {entry}"));
    }
    let parts: Vec<&str> = entry.split('/').collect();
    if parts.iter().any(|p| *p == "..") {
        return Err(anyhow::anyhow!("path traversal in bundle: {entry}"));
    }
    if parts.iter().any(|p| p.starts_with('.') && *p != ".") {
        // "." is fine only as final component of a dir, but we don't expect it
        return Err(anyhow::anyhow!("unsafe entry in bundle: {entry}"));
    }
    let id_s = video_id.to_string();
    match parts[0] {
        "hls" => {
            if parts.len() < 3 {
                return Err(anyhow::anyhow!("bad hls entry: {entry}"));
            }
            if parts[1] != id_s {
                return Err(anyhow::anyhow!("bundle id mismatch: {entry}"));
            }
            let filename = parts[2];
            if !filename.ends_with(".ts") && filename != "playlist.m3u8" {
                return Err(anyhow::anyhow!("bad hls file name: {filename}"));
            }
            Ok(EntrySpec {
                rel: format!("hls/{id_s}/{filename}"),
                kind: EntryKind::HlS,
            })
        }
        "thumbnails" => {
            if parts.len() != 2 { // thumbnails/{filename}
                return Err(anyhow::anyhow!("bad thumbnail entry: {entry}"));
            }
            if parts[1] != format!("{id_s}.jpg") {
                return Err(anyhow::anyhow!("bundle id mismatch: {entry}"));
            }
            Ok(EntrySpec {
                rel: format!("thumbnails/{id_s}.jpg"),
                kind: EntryKind::Thumbnail,
            })
        }
        "audio" => {
            if parts.len() != 2 {
                return Err(anyhow::anyhow!("bad audio entry: {entry}"));
            }
            if parts[1] != format!("{id_s}.m4a") {
                return Err(anyhow::anyhow!("bundle id mismatch: {entry}"));
            }
            Ok(EntrySpec {
                rel: format!("audio/{id_s}.m4a"),
                kind: EntryKind::Audio,
            })
        }
        _ => Err(anyhow::anyhow!("unexpected top-level dir in bundle: {entry}")),
    }
}

/// What the unpacked bundle saved under `data_dir`.
#[derive(Debug)]
pub struct UnpackedArtifacts {
    /// Relative path under data_dir ("{video_id}/playlist.m3u8"), or None.
    pub m3u8_rel: Option<String>,
    /// Relative path under data_dir ("{video_id}.jpg"), or None.
    pub thumb_rel: Option<String>,
    /// Relative path under data_dir ("audio/{video_id}.m4a"), or None.
    pub audio_rel: Option<String>,
}

/// Extract a zip bundle into `data_dir`. Returns the paths for the DB.
pub fn unpack_artifacts(bytes: &[u8], data_dir: &Path, video_id: u64) -> Result<UnpackedArtifacts> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;

    if archive.len() > MAX_ENTRY_COUNT {
        return Err(anyhow::anyhow!("bundle too large ({} entries)", archive.len()));
    }

    // Pre-validate every entry before touching the filesystem.
    let files: Vec<(String, u64)> = {
        let mut out = Vec::new();
        for i in 0..archive.len() {
            let entry = archive.by_index_raw(i)?;
            let name = entry.name()?;
            let name = name.to_string();
            if entry.is_dir() {
                return Err(anyhow::anyhow!("directory in bundle not allowed"));
            }
            out.push((name, entry.size()));
        }
        out
    };
    let mut plans: Vec<(EntrySpec, String)> = Vec::new();
    for (name, size) in &files {
        if *size == 0 {
            return Err(anyhow::anyhow!("zero-size entry in bundle: {name}"));
        }
        let spec = validate_entry_path(name, video_id)?;
        plans.push((spec, name.to_string()));
    }
    total_size_check(&files, MAX_TOTAL_BYTES)?;

    // Extract.
    let mut m3u8_rel: Option<String> = None;
    let mut thumb_rel: Option<String> = None;
    let mut audio_rel: Option<String> = None;

    for (spec, name) in plans {
        let entry = archive.by_name(&name)?;
        let size = entry.size();
        let dest = data_dir.join(&spec.rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut buf: Vec<u8> = Vec::new();
        entry.take(size).read_to_end(&mut buf)?;
        std::fs::write(&dest, &buf)?;

        match spec.kind {
            EntryKind::HlS => {
                if spec.rel.ends_with("playlist.m3u8") {
                    let parts: Vec<&str> = spec.rel.split('/').collect();
                    let name_rest = parts.get(2).map(|s| s.to_string()).unwrap_or_default();
                    m3u8_rel = Some(format!("{}/{}", video_id, name_rest));
                }
            }
            EntryKind::Thumbnail => thumb_rel = Some(format!("{video_id}.jpg")),
            EntryKind::Audio => audio_rel = Some(format!("audio/{video_id}.m4a")),
        }
    }

    // The playable check: hls/playlist.m3u8 must exist for the video to be playable.
    Ok(UnpackedArtifacts {
        m3u8_rel,
        thumb_rel,
        audio_rel,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(p: &Path, data: &[u8]) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }

    #[test]
    fn round_trip_unpacks_playlist_and_thumb_and_audio() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path();
        let hls_dir = data_dir.join("hls").join("42");
        write_file(&hls_dir.join("playlist.m3u8"), b"#EXTM3U\n#EXT-X-VERSION:3\n");
        write_file(&hls_dir.join("seg_001.ts"), b"seg-1");
        write_file(&hls_dir.join("seg_002.ts"), b"seg-2");
        write_file(&data_dir.join("thumbnails").join("42.jpg"), b"jpeg");
        write_file(&data_dir.join("audio").join("42.m4a"), b"audio");

        let zip = create_artifact_zip(&hls_dir, 42, Some(&data_dir.join("thumbnails").join("42.jpg")), Some(&data_dir.join("audio").join("42.m4a"))).unwrap();

        // Fresh unpack target to prove bytes round-trip.
        let out = tempfile::tempdir().unwrap();
        let unpacked = unpack_artifacts(&zip, out.path(), 42).unwrap();
        assert_eq!(unpacked.m3u8_rel.as_deref(), Some("42/playlist.m3u8"));
        assert_eq!(unpacked.thumb_rel.as_deref(), Some("42.jpg"));
        assert_eq!(unpacked.audio_rel.as_deref(), Some("audio/42.m4a"));
        assert!(out.path().join("hls").join("42").join("seg_001.ts").exists());
        assert!(out.path().join("hls").join("42").join("playlist.m3u8").exists());
        assert!(out.path().join("thumbnails").join("42.jpg").exists());
        assert!(out.path().join("audio").join("42.m4a").exists());
    }

    #[test]
    fn unpack_rejects_path_traversal() {
        // Hand-scrafted hostile zip (any prefix that would escape data_dir).
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::<u8>::new()));
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("hls/evil/../../evil.ts", options.clone()).unwrap();
        std::io::Write::write_all(&mut writer, b"x").unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        assert!(unpack_artifacts(&bytes, Path::new("/tmp/nonexistent"), 1).is_err());
    }

    #[test]
    fn create_omits_missing_media() {
        let tmp = tempfile::tempdir().unwrap();
        let hls_dir = tmp.path().join("hls").join("7");
        write_file(&hls_dir.join("playlist.m3u8"), b"#EXTM3U");
        // No thumbnail or audio — zip must still be valid.
        let zip = create_artifact_zip(&hls_dir, 7, None, None).unwrap();
        let unpacked = unpack_artifacts(&zip, tmp.path(), 7).unwrap();
        assert_eq!(unpacked.m3u8_rel.as_deref(), Some("7/playlist.m3u8"));
        assert_eq!(unpacked.thumb_rel, None);
        assert_eq!(unpacked.audio_rel, None);
    }
}

fn total_size_check(files: &[(String, u64)], cap: u64) -> Result<()> {
    let total: u64 = files.iter().map(|(_, s)| s).sum();
    if total > cap {
        return Err(anyhow::anyhow!("bundle too large (over {cap} bytes)"));
    }
    Ok(())
}
