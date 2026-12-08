// search2 / search3: full-text search across artists, albums, and songs.
// search3 returns the ID3 shapes, search2 the legacy Artist/Album shapes;
// both run the same Tidal search.
use serde_json::Value;

use crate::navidrome::models::{
    Album, Artist, SearchResult2, SearchResult2Response, SearchResult3, SearchResult3Response,
};
use crate::navidrome::params::QueryParams;
use super::{fail, ok};
use crate::tidal::mapping::{album_from_tidal, artist_from_tidal, search_items, song_from_track};

// One count/offset page of a search section. Subsonic defaults the
// count to 20 and the offset to 0.
fn page<'a>(
    items: impl Iterator<Item = &'a Value>,
    count: Option<u32>,
    offset: Option<u32>,
) -> Vec<Value> {
    items
        .skip(offset.unwrap_or(0) as usize)
        .take(count.unwrap_or(20) as usize)
        .cloned()
        .collect()
}

// The bare items of a favorites list ({ items: [{ created, item }] }).
fn favorite_items(list: &Value) -> impl Iterator<Item = &Value> {
    list["items"].as_array().into_iter().flatten().map(|e| &e["item"])
}

// The sections of an empty query: the user's Tidal collection. OpenSubsonic
// defines an empty search3 query as "everything on the server", and
// clients that mirror the library (Rufin, Symfonium, ...) page through
// it that way. The whole Tidal catalog cannot be listed, so the library
// here is what the user has favorited.
fn collection_parts(
    q: &QueryParams,
    albums: &Value,
    artists: &Value,
    tracks: &Value,
) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    (
        page(favorite_items(artists), q.artist_count, q.artist_offset),
        page(favorite_items(albums), q.album_count, q.album_offset),
        page(favorite_items(tracks), q.song_count, q.song_offset),
    )
}

// Run the Tidal search and slice each section by its count/offset. An
// empty query lists the user's favorites instead. Ok(None) is an
// empty query that asked for no section at all, answered without a
// fetch. Err carries the (code, message) for the failure.
async fn search_parts(
    q: &QueryParams,
) -> Result<Option<(Vec<Value>, Vec<Value>, Vec<Value>)>, (u32, String)> {
    let Some(query) = q.query.as_deref() else {
        return Err((10, "Required parameter missing".into()));
    };
    if query.trim().is_empty() {
        if [q.artist_count, q.album_count, q.song_count] == [Some(0); 3] {
            return Ok(None);
        }
        return match super::favorites::fetch_favorites().await {
            Ok((albums, artists, tracks)) => {
                Ok(Some(collection_parts(q, &albums, &artists, &tracks)))
            }
            Err(()) => Err((0, "Favorites unavailable".into())),
        };
    }
    let result = match crate::tidal::client().search(query).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("tidal search failed: {e}");
            return Err((0, format!("Search failed: {}", e.user_reason())));
        }
    };
    let slice = |section: &str, count: Option<u32>, offset: Option<u32>| {
        page(search_items(&result, section).into_iter(), count, offset)
    };
    Ok(Some((
        slice("artists", q.artist_count, q.artist_offset),
        slice("albums", q.album_count, q.album_offset),
        slice("tracks", q.song_count, q.song_offset),
    )))
}

pub async fn search3(q: QueryParams) -> Result<warp::reply::Json, warp::Rejection> {
    let empty = || SearchResult3 {
        artist: vec![],
        album: vec![],
        song: vec![],
    };
    let (artists, albums, songs) = match search_parts(&q).await {
        Ok(Some(v)) => v,
        Ok(None) => return Ok(ok(SearchResult3Response { search_result: empty() })),
        Err((code, msg)) => return Ok(fail(code, msg)),
    };
    Ok(ok(SearchResult3Response {
        search_result: SearchResult3 {
            artist: artists.iter().filter_map(artist_from_tidal).collect(),
            album: albums.iter().filter_map(album_from_tidal).collect(),
            song: songs.iter().filter_map(song_from_track).collect(),
        },
    }))
}

pub async fn search2(q: QueryParams) -> Result<warp::reply::Json, warp::Rejection> {
    let empty = || SearchResult2 {
        artist: vec![],
        album: vec![],
        song: vec![],
    };
    let (artists, albums, songs) = match search_parts(&q).await {
        Ok(Some(v)) => v,
        Ok(None) => return Ok(ok(SearchResult2Response { search_result: empty() })),
        Err((code, msg)) => return Ok(fail(code, msg)),
    };
    Ok(ok(SearchResult2Response {
        search_result: SearchResult2 {
            artist: artists
                .iter()
                .filter_map(artist_from_tidal)
                .map(|a| Artist::from(&a))
                .collect(),
            album: albums
                .iter()
                .filter_map(album_from_tidal)
                .map(|a| Album::from(&a))
                .collect(),
            song: songs.iter().filter_map(song_from_track).collect(),
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn list(ids: &[u64]) -> Value {
        json!({ "items": ids.iter().map(|id| json!({
            "created": "2026-01-01T00:00:00.000+0000",
            "item": { "id": id },
        })).collect::<Vec<_>>() })
    }

    fn ids(items: &[Value]) -> Vec<u64> {
        items.iter().filter_map(|v| v["id"].as_u64()).collect()
    }

    #[test]
    fn an_empty_query_pages_through_the_collection() {
        // The library mirror call: songs only, second page of two.
        let q = QueryParams {
            query: Some(String::new()),
            artist_count: Some(0),
            album_count: Some(0),
            song_count: Some(2),
            song_offset: Some(2),
            ..Default::default()
        };
        let (artists, albums, songs) =
            collection_parts(&q, &list(&[10, 11]), &list(&[20]), &list(&[1, 2, 3, 4, 5]));
        assert!(artists.is_empty());
        assert!(albums.is_empty());
        assert_eq!(ids(&songs), [3, 4]);
    }

    #[test]
    fn an_empty_query_defaults_to_twenty_per_section() {
        let q = QueryParams {
            query: Some(String::new()),
            ..Default::default()
        };
        let many: Vec<u64> = (1..=30).collect();
        let (artists, albums, songs) =
            collection_parts(&q, &list(&[20, 21]), &list(&many), &list(&[]));
        assert_eq!(artists.len(), 20);
        assert_eq!(ids(&albums), [20, 21]);
        assert!(songs.is_empty());
    }
}
