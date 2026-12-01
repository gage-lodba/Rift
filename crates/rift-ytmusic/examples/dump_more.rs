//! Probe: fetch a playlist and a track's credits.
//!
//! ```text
//! cargo run -p rift-ytmusic --example dump_more
//! cargo run -p rift-ytmusic --example dump_more -- <playlist-id> [limit]
//! ```
//!
//! The track count is the thing to read: compare it with the count the
//! playlist's own page shows. A playlist longer than one page (100 rows) that
//! comes back as exactly 100 means pagination broke — `capture playlist` shows
//! which page lost its continuation.

use rift_ytmusic::Client;

/// The playlist fetched when no id is given (complete in one page).
const DEFAULT_PLAYLIST: &str = "PL2_OBreMn7FrsiSW0VDZjdq0xqUKkZYHT";
/// Tracks requested when no limit is given.
const DEFAULT_LIMIT: usize = 300;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let playlist_id = args.first().map_or(DEFAULT_PLAYLIST, String::as_str);
    let limit = match args.get(1) {
        Some(limit) => limit.parse()?,
        None => DEFAULT_LIMIT,
    };

    let client = Client::new()?;

    let playlist = client.playlist(playlist_id, limit).await?;
    println!("\"{}\" — {} tracks", playlist.name, playlist.tracks.len());
    for t in playlist.tracks.iter().take(3) {
        println!("  - {} \"{}\" by {}", t.id, t.title, t.artist);
    }

    let (artists, album, album_id) = client.track_credits("khnokW3Mw24").await?;
    let artists: Vec<String> = artists
        .iter()
        .map(|a| format!("{} ({:?})", a.name, a.id))
        .collect();
    println!(
        "credits: artists=[{}], album={:?} ({:?})",
        artists.join(", "),
        album,
        album_id
    );

    Ok(())
}
