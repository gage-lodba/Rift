//! Probe: capture raw `/browse` responses and report what the parsers make of
//! them. This is the capture step in front of `prune_fixture`, and the quickest
//! way to see which part of a page moved when a parser starts returning less.
//!
//! ```text
//! cargo run -p rift-ytmusic --example capture -- browse <browse-id> <out.json>
//! cargo run -p rift-ytmusic --example capture -- playlist <playlist-id> <out-dir> [max-pages]
//! ```
//!
//! `browse` writes one page (`UC…` artist, `MPREb_…` album, `VL…` playlist) and
//! prints the renderer its `/header` carries plus the parsed summary.
//!
//! `playlist` writes `<out-dir>/page-0.json` (the `VL<id>` page) and
//! `<out-dir>/page-N.json` for every continuation the parser finds, with one
//! line per page: rows seen, tracks kept, and whether a continuation token was
//! found. A page that reports 100 rows and no token on a longer playlist means
//! the token moved.
//!
//! The dumps are raw responses, with the response envelope and every tracking
//! field still in them: write them under the git-ignored `artifacts/`, never
//! into the repository. Only `prune_fixture` output is a fixture.

use std::fs;
use std::path::Path;

use rift_ytmusic::{raw, Client};
use serde_json::Value;

/// Continuation pages followed when no `max-pages` argument is given.
const DEFAULT_MAX_PAGES: usize = 3;

type Outcome = Result<(), Box<dyn std::error::Error>>;

fn write_json(path: &Path, value: &Value) -> Outcome {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_string_pretty(value)?)?;
    Ok(())
}

/// The renderer keys directly under the response's `/header`, which is where a
/// header change shows up first.
fn header_renderers(page: &Value) -> Vec<&str> {
    page.get("header")
        .and_then(Value::as_object)
        .map(|header| header.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

async fn browse(client: &Client, browse_id: &str, out: &Path) -> Outcome {
    let page = client.browse_raw(browse_id).await?;
    write_json(out, &page)?;
    println!("{browse_id} -> {}", out.display());
    println!("  /header renderers: {:?}", header_renderers(&page));
    if browse_id.starts_with("UC") {
        match raw::artist_page(&page, browse_id) {
            Some(artist) => println!(
                "  artist: {:?} subscribers={:?} image={} description={} tracks={} albums={} \
                 show-all={:?}",
                artist.name,
                artist.subscribers,
                !artist.image.is_empty(),
                artist.description.is_some(),
                artist.tracks.len(),
                artist.albums.len(),
                artist.tracks_playlist_id
            ),
            None => println!("  artist: NOT PARSED"),
        }
    } else if browse_id.starts_with("MPREb_") {
        match raw::album_page(&page, browse_id) {
            Some(album) => println!(
                "  album: {:?} by {:?} tracks={}",
                album.name,
                album.artist,
                album.tracks.len()
            ),
            None => println!("  album: NOT PARSED"),
        }
    } else {
        report_playlist_page(0, &page);
    }
    Ok(())
}

fn report_playlist_page(index: usize, page: &Value) {
    let parsed = raw::playlist_page(page);
    println!(
        "  page {index}: rows={} tracks={} name={:?} continuation={}",
        parsed.items_seen,
        parsed.tracks.len(),
        parsed.name,
        parsed.continuation.is_some()
    );
}

async fn playlist(client: &Client, playlist_id: &str, dir: &Path, max_pages: usize) -> Outcome {
    let bare = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
    let mut page = client.browse_raw(&format!("VL{bare}")).await?;
    write_json(&dir.join("page-0.json"), &page)?;
    println!("{bare} -> {}", dir.display());
    report_playlist_page(0, &page);

    for index in 1..=max_pages {
        let Some(token) = raw::playlist_page(&page).continuation else {
            break;
        };
        page = client.browse_continuation_raw(&token).await?;
        write_json(&dir.join(format!("page-{index}.json")), &page)?;
        report_playlist_page(index, &page);
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Outcome {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let client = Client::new()?;
    match args.as_slice() {
        ["browse", browse_id, out] => browse(&client, browse_id, Path::new(out)).await,
        ["playlist", id, dir] => playlist(&client, id, Path::new(dir), DEFAULT_MAX_PAGES).await,
        ["playlist", id, dir, pages] => playlist(&client, id, Path::new(dir), pages.parse()?).await,
        _ => {
            eprintln!("usage: capture browse <browse-id> <out.json>");
            eprintln!("       capture playlist <playlist-id> <out-dir> [max-pages]");
            std::process::exit(2);
        }
    }
}
