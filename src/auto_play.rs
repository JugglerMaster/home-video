//! Auto-play: suggest the next video for the current video based on shared
//! tags (the only style signal available) + favorite flag + recency.
//!
//! The score is kept deliberately transparent and inspectable so users can
//! judge whether a suggestion is reasonable.

use crate::db::{Db, Video};
use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

/// Distinct shared tag count (the dominant signal).
fn shared_tag_count(a: &str, b: &str) -> u32 {
    let set_a: HashSet<String> = a.split(',').map(|t| t.trim().to_lowercase()).filter(|s| !s.is_empty()).collect();
    let set_b: HashSet<String> = b.split(',').map(|t| t.trim().to_lowercase()).filter(|s| !s.is_empty()).collect();
    set_a.intersection(&set_b).count() as u32
}

/// Bonus for a video marked favorite by the user.
fn favorite_bonus(v: &Video) -> i32 {
    if v.favorite { 2 } else { 0 }
}

/// Bonus for recently-touched videos (updated within 30 days).
fn recency_bonus(v: &Video) -> i32 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let secs = v.updated_at.split('.').next().unwrap_or("0").parse::<u64>().unwrap_or(0);
    if now >= secs && now - secs < 30 * 24 * 3600 { 1 } else { 0 }
}

/// Current video's playlist id, if it is in any playlist.
fn playlist_of(db: &Db, video_id: u64) -> Option<u64> {
    db.get_playlist_id_for_video(video_id)
}

/// Choose the next video for the given video id.
///
/// Returns `None` when nothing qualifies (e.g. no shared tag, no library
/// matches). The current video itself and any video in the same playlist
/// are excluded.
pub fn suggest_next(db: &Db, current_id: u64) -> Option<u64> {
    let current = db.get_video_by_id(current_id).ok().flatten()?;
    let playlist_id = playlist_of(db, current_id);
    let mut excluded: HashSet<u64> = HashSet::new();
    excluded.insert(current_id);
    if let Some(pid) = playlist_id {
        for v in db.get_videos_by_playlist(pid).unwrap_or_default() {
            excluded.insert(v.id); // playlist items already ordered — skip wholesale
        }
    }
    let all = db.get_videos_sorted("created_at", "desc").unwrap_or_default();
    let mut best: Option<(u64, i32)> = None;
    for v in &all {
        if excluded.contains(&v.id) {
            continue;
        }
        let shared = shared_tag_count(&current.tags, &v.tags);
        if shared == 0 {
            continue; // hard rule: at least one shared tag required
        }
        let score = shared as i32 + favorite_bonus(v) + recency_bonus(v);
        let best_score = best.map(|(_, s)| s).unwrap_or(0);
        if score > best_score {
            best = Some((v.id, score));
        }
    }
    best.map(|(id, _)| id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Video;

    fn video(id: u64, tags: &str, favorite: bool, created_at: &str, updated_at: &str) -> Video {
        Video {
            id,
            fingerprint: format!("fp{id}"),
            path: format!("/video{id}.mp4"),
            title: format!("Video {id}"),
            description: String::new(),
            tags: tags.to_string(),
            duration: 600.0,
            resolution: "1920x1080".to_string(),
            codec: "h264".to_string(),
            size: 1000,
            bitrate: 100,
            created_at: created_at.to_string(),
            updated_at: updated_at.to_string(),
            hls_m3u8: String::new(),
            thumbnail_path: String::new(),
            playback_position: 0.0,
            favorite,
            audio_path: String::new(),
            folder_id: None,
        }
    }

    #[test]
    fn shared_tag_count_counts_only_distinct_shared() {
        assert_eq!(shared_tag_count("music,rock", "rock,pop"), 1);
        assert_eq!(shared_tag_count("music", "music"), 1);
        assert_eq!(shared_tag_count("music", "jazz"), 0);
        assert_eq!(shared_tag_count("", "music"), 0);
        assert_eq!(shared_tag_count("music", ""), 0);
    }

    #[test]
    fn favorite_bonus_is_two_points() {
        assert_eq!(favorite_bonus(&video(1, "music", true, "0.0", "0.0")), 2);
        assert_eq!(favorite_bonus(&video(1, "music", false, "0.0", "0.0")), 0);
    }

    #[test]
    fn recency_bonus_only_within_30_days() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(recency_bonus(&video(1, "music", false, "0.0", &format!("{}.0", now - 3600))), 1);
        assert_eq!(recency_bonus(&video(1, "music", false, "0.0", &format!("{}.0", now - 60 * 24 * 3600))), 0);
    }

}
