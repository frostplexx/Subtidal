// Favorite mutations (star/unstar): add via POST, remove via DELETE on
// the v2 userCollection relationship endpoints. Both endpoints are
// idempotent — Tidal answers 200/204 for a duplicate add and for a
// remove of a non-favorite — so repeat clicks are harmless.
use super::TidalClient;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FavoriteKind {
    Track,
    Album,
    Artist,
}

impl FavoriteKind {
    // The userCollection resource path segment.
    fn collection(self) -> &'static str {
        match self {
            FavoriteKind::Track => "Tracks",
            FavoriteKind::Album => "Albums",
            FavoriteKind::Artist => "Artists",
        }
    }

    // The JSON:API resource type of the favorited item.
    fn resource_type(self) -> &'static str {
        match self {
            FavoriteKind::Track => "tracks",
            FavoriteKind::Album => "albums",
            FavoriteKind::Artist => "artists",
        }
    }
}

impl TidalClient {
    // After any favorite change, drop the cached favorites lists so the
    // next getStarred/getAlbumList2 read fresh data. The cache key is the
    // full path plus query, so a prefix match covers all pages of a list.
    // The list reads use the v1 /users/{id}/favorites/* endpoints; the v2
    // userCollection prefixes are cleared too for the kept v2 readers.
    // startScan's "rescan the library": favorites changed from another
    // Tidal client become visible without waiting out the 6h cache.
    pub fn refresh_library(&self) {
        self.invalidate_favorites_cache();
    }

    fn invalidate_favorites_cache(&self) {
        for prefix in [
            "/userCollectionTracks/me",
            "/userCollectionAlbums/me",
            "/userCollectionArtists/me",
        ] {
            let _ = self
                .meta_cache
                .invalidate_entries_if(move |k, _| k.starts_with(prefix));
        }
        // The v1 favorites keys embed the user id. The mutation just ran
        // with a valid token, so the stored id is available.
        if let Some(uid) = self.user_id_from_tokens() {
            let v1 = format!("/users/{uid}/favorites/");
            let _ = self
                .meta_cache
                .invalidate_entries_if(move |k, _| k.starts_with(&v1));
        }
    }

    pub async fn add_favorite(&self, kind: FavoriteKind, id: u64) -> Result<(), super::Error> {
        self.toggle_favorite(kind, id, reqwest::Method::POST).await
    }

    pub async fn remove_favorite(&self, kind: FavoriteKind, id: u64) -> Result<(), super::Error> {
        self.toggle_favorite(kind, id, reqwest::Method::DELETE).await
    }

    async fn toggle_favorite(
        &self,
        kind: FavoriteKind,
        id: u64,
        method: reqwest::Method,
    ) -> Result<(), super::Error> {
        let payload = serde_json::json!({
            "data": [{
                "id": id.to_string(),
                "type": kind.resource_type(),
            }],
        });
        let path = format!(
            "/userCollection{}/me/relationships/items",
            kind.collection()
        );
        self.openapi_send(method, &path, Some(&payload)).await?;
        self.invalidate_favorites_cache();
        Ok(())
    }

    // --- v1 backups (dead code) ------------------------------------
    #[allow(dead_code)]
    fn invalidate_favorites_cache_v1(&self, user_id: u64) {
        let prefix = format!("/users/{user_id}/favorites");
        let _ = self
            .meta_cache
            .invalidate_entries_if(move |k, _| k.starts_with(&prefix));
    }

    #[allow(dead_code)]
    pub async fn add_favorite_v1(&self, kind: FavoriteKind, id: u64) -> Result<(), super::Error> {
        let user_id = self.user_id().await?;
        let token = self.access_token().await?;
        let id_str = id.to_string();
        let field = match kind {
            FavoriteKind::Track => "trackId",
            FavoriteKind::Album => "albumId",
            FavoriteKind::Artist => "artistId",
        };
        let list = kind.collection().to_lowercase();
        let url = format!("{}/users/{user_id}/favorites/{list}", super::API_URL);
        let mut req = self.http.post(&url).bearer_auth(token);
        if let Some(cc) = self.country_code().await? {
            req = req.query(&[("countryCode", cc)]);
        }
        let resp = req.form(&[(field, id_str.as_str())]).send().await?;
        let status = resp.status();
        if status.is_success() {
            self.invalidate_favorites_cache_v1(user_id);
            Ok(())
        } else {
            Err(super::Error::Tidal(
                status.as_u16(),
                resp.text().await.unwrap_or_default(),
            ))
        }
    }

    #[allow(dead_code)]
    pub async fn remove_favorite_v1(&self, kind: FavoriteKind, id: u64) -> Result<(), super::Error> {
        let user_id = self.user_id().await?;
        let token = self.access_token().await?;
        let list = kind.collection().to_lowercase();
        let url = format!(
            "{}/users/{user_id}/favorites/{list}/{id}",
            super::API_URL
        );
        let mut req = self.http.delete(&url).bearer_auth(token);
        if let Some(cc) = self.country_code().await? {
            req = req.query(&[("countryCode", cc)]);
        }
        let resp = req.send().await?;
        let status = resp.status();
        if status.is_success() {
            self.invalidate_favorites_cache_v1(user_id);
            Ok(())
        } else {
            Err(super::Error::Tidal(
                status.as_u16(),
                resp.text().await.unwrap_or_default(),
            ))
        }
    }
}
// The whole favorites list of one kind from the v1 endpoint: 1000-item
// pages fetched in parallel, in one request for most libraries. The v2
// userCollection walk is fixed at 20 per page, so a 500-album library
// cost 25 sequential round trips there. Both v1 lists carry the same
// { item, created } wrapper the mappers read.
async fn favorites_v1_all(
    client: &'static TidalClient,
    list: &str,
) -> Result<Vec<serde_json::Value>, super::Error> {
    let user_id = client.user_id().await?;
    favorites_v1_entries(client, &format!("/users/{user_id}/favorites/{list}")).await
}

// Every { item, created } entry of a v1 favorites list, newest first,
// each item once.
//
// Tidal's DATE order has no tiebreak: entries favorited in the same
// instant (a bulk import, an "add all to collection") come back in a
// different order on each offset page, so a long list repeats some
// entries and skips as many others. Seen on a 5518-track library: 22
// tracks listed twice and 22 never. Clients that mirror the library
// keyed by id reject the repeats (Rufin fails its whole sync on a
// UNIQUE constraint). So drop the repeats, and when there were any,
// walk the list once more by name to pick up the entries the date walk
// skipped.
pub(crate) async fn favorites_v1_entries(
    client: &'static TidalClient,
    path: &str,
) -> Result<Vec<serde_json::Value>, super::Error> {
    let by_date = super::v1_pages_parallel(
        client,
        path,
        &client.meta_cache,
        &[("order", "DATE"), ("orderDirection", "DESC")],
        1000,
        8,
    )
    .await?;
    let (mut entries, repeated) = drop_repeated_entries(by_date);
    if repeated > 0 {
        tracing::warn!("{path}: Tidal listed {repeated} favorites twice; re-reading by name");
        let by_name = super::v1_pages_parallel(
            client,
            path,
            &client.meta_cache,
            &[("order", "NAME"), ("orderDirection", "ASC")],
            1000,
            8,
        )
        .await?;
        add_missing_entries(&mut entries, by_name);
    }
    Ok(entries)
}

fn entry_id(entry: &serde_json::Value) -> Option<u64> {
    entry["item"]["id"].as_u64()
}

// Keep the first entry for each item id, in order. Entries without an
// id are kept as they are. Returns the entries and how many were dropped.
fn drop_repeated_entries(entries: Vec<serde_json::Value>) -> (Vec<serde_json::Value>, usize) {
    let mut seen = std::collections::HashSet::new();
    let before = entries.len();
    let kept: Vec<_> = entries
        .into_iter()
        .filter(|e| entry_id(e).is_none_or(|id| seen.insert(id)))
        .collect();
    let dropped = before - kept.len();
    (kept, dropped)
}

// Append the entries of `more` whose item is not in `entries` yet, then
// restore newest-first order. The sort is stable, so entries sharing a
// timestamp keep their order, and entries without one go last.
fn add_missing_entries(entries: &mut Vec<serde_json::Value>, more: Vec<serde_json::Value>) {
    let mut seen: std::collections::HashSet<u64> = entries.iter().filter_map(entry_id).collect();
    entries.extend(
        more.into_iter()
            .filter(|e| entry_id(e).is_some_and(|id| seen.insert(id))),
    );
    entries.sort_by(|a, b| b["created"].as_str().cmp(&a["created"].as_str()));
}

// One offset/limit slice of a favorites list, plus the full count, in
// the shape the v2 walk produced: { items, totalNumberOfItems }. Boxed:
// the parallel walk would otherwise deepen every caller's state
// machine past the trait solver's recursion limit.
pub(crate) fn favorites_v1_slice(
    client: &'static TidalClient,
    list: &str,
    offset: u32,
    limit: u32,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<serde_json::Value, super::Error>> + Send>> {
    let list = list.to_string();
    Box::pin(async move {
    let all = favorites_v1_all(client, &list).await?;
    let total = all.len();
    let items: Vec<serde_json::Value> = all
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .collect();
    Ok(serde_json::json!({ "items": items, "totalNumberOfItems": total }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn entry(id: u64, created: &str) -> Value {
        json!({ "created": created, "item": { "id": id } })
    }

    fn ids(entries: &[Value]) -> Vec<u64> {
        entries.iter().filter_map(entry_id).collect()
    }

    #[test]
    fn repeated_entries_keep_their_first_position() {
        let t = "2025-06-09T23:17:06.493+0000";
        let (kept, dropped) = drop_repeated_entries(vec![
            entry(1, t),
            entry(2, t),
            entry(3, t),
            entry(2, t),
            entry(1, t),
        ]);
        assert_eq!(ids(&kept), [1, 2, 3]);
        assert_eq!(dropped, 2);
    }

    #[test]
    fn entries_without_an_id_are_kept() {
        let (kept, dropped) =
            drop_repeated_entries(vec![json!({ "item": {} }), json!({ "item": {} })]);
        assert_eq!(kept.len(), 2);
        assert_eq!(dropped, 0);
    }

    #[test]
    fn skipped_entries_come_back_in_date_order() {
        // The date walk saw 1, 2 and 4; the name walk also has 3 and 5.
        let mut entries = vec![
            entry(1, "2026-01-03T00:00:00.000+0000"),
            entry(2, "2026-01-02T00:00:00.000+0000"),
            entry(4, "2026-01-01T00:00:00.000+0000"),
        ];
        add_missing_entries(
            &mut entries,
            vec![
                entry(5, "2025-12-31T00:00:00.000+0000"),
                entry(4, "2026-01-01T00:00:00.000+0000"),
                entry(3, "2026-01-02T00:00:00.000+0000"),
                entry(1, "2026-01-03T00:00:00.000+0000"),
            ],
        );
        assert_eq!(ids(&entries), [1, 2, 3, 4, 5]);
    }
}
