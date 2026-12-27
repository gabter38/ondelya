//! Finding the music video that goes with a song.

use anyhow::{Context as _, Result};
use serde_json::{Value, json};

const SEARCH: &str = "https://music.youtube.com/youtubei/v1/search?prettyPrint=false";
/// The "videos" filter of the YouTube Music search.
const VIDEOS: &str = "EgWKAQIQAWoKEAkQChAFEAMQBA%3D%3D";

/// The video id of the official music video for a song, or none when there is no official one.
/// Fan uploads and remixes are left out: they are rarely the song that was asked for.
pub async fn find(title: String, artists: String) -> Result<Option<String>> {
    let artist = artists
        .split([',', '&'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let body = json!({
        "context": {"client": {"clientName": "WEB_REMIX", "clientVersion": "1.20260101.01.00"}},
        "query": format!("{artist} {title}"),
        "params": VIDEOS,
    })
    .to_string();
    // A search that fails once often answers the second time, and a missed clip is not retried.
    let mut last = None;
    for _ in 0..2 {
        match ask(&body).await {
            Ok(answer) => return Ok(pick(&answer, &title, &artists)),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("the clip search did not run")))
}

async fn ask(body: &str) -> Result<Value> {
    let text = reqwest::Client::new()
        .post(SEARCH)
        .header("Content-Type", "application/json")
        .header("Origin", "https://music.youtube.com")
        .timeout(std::time::Duration::from_secs(8))
        .body(body.to_owned())
        .send()
        .await
        .context("cannot search for the clip")?
        .error_for_status()
        .context("the clip search was refused")?
        .text()
        .await
        .context("cannot read the clip search")?;
    serde_json::from_str(&text).context("cannot decode the clip search")
}

fn pick(answer: &Value, title: &str, artists: &str) -> Option<String> {
    let wanted = plain(
        title
            .split(['(', '['])
            .next()
            .unwrap_or(title)
            .split(" - ")
            .next()?,
    );
    let artists: Vec<String> = artists
        .split([',', '&'])
        .map(plain)
        .filter(|artist| !artist.is_empty())
        .collect();
    let mut rows = Vec::new();
    collect(answer, &mut rows);
    rows.into_iter().find_map(|row| {
        let id = row.pointer("/playlistItemData/videoId")?.as_str()?;
        if !row.to_string().contains("MUSIC_VIDEO_TYPE_OMV") {
            return None;
        }
        let name = plain(&column(row, 0));
        let by = plain(&column(row, 1));
        let title_fits = !wanted.is_empty()
            && (name.contains(&wanted) || (!name.is_empty() && wanted.contains(&name)));
        let artist_fits = artists
            .iter()
            .any(|artist| by.contains(artist) || name.contains(artist));
        (title_fits && artist_fits).then(|| id.to_owned())
    })
}

fn collect<'a>(value: &'a Value, rows: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            if let Some(row) = map.get("musicResponsiveListItemRenderer") {
                rows.push(row);
            }
            map.values().for_each(|value| collect(value, rows));
        }
        Value::Array(list) => list.iter().for_each(|value| collect(value, rows)),
        _ => {}
    }
}

fn column(row: &Value, index: usize) -> String {
    let path = format!("/flexColumns/{index}/musicResponsiveListItemFlexColumnRenderer/text/runs");
    let runs = row.pointer(&path).and_then(Value::as_array);
    runs.into_iter()
        .flatten()
        .filter_map(|run| run.get("text").and_then(Value::as_str))
        .collect()
}

fn plain(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|letter| letter.is_alphanumeric())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, name: &str, by: &str, kind: &str) -> Value {
        let text = |value: &str| json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": value}]}}});
        json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": {"videoId": id},
            "flexColumns": [text(name), text(by)],
            "kind": kind,
        }})
    }

    #[test]
    fn keeps_only_the_official_video_of_the_asked_song() {
        let answer = json!([
            row(
                "fan",
                "Papaoutai (remix)",
                "Someone",
                "MUSIC_VIDEO_TYPE_UGC"
            ),
            row("other", "Formidable", "Stromae", "MUSIC_VIDEO_TYPE_OMV"),
            row("clip", "Papaoutai", "Stromae", "MUSIC_VIDEO_TYPE_OMV"),
        ]);
        assert_eq!(
            pick(&answer, "Papaoutai (Radio Edit)", "Stromae"),
            Some("clip".to_owned())
        );
        assert_eq!(pick(&answer, "Alors on danse", "Stromae"), None);
    }
}
