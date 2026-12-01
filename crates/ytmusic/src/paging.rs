//! Walking a list through its continuation tokens.
//!
//! The loop is independent of the network: it asks a `fetch` closure for each page, so the
//! tests feed it fixtures.

use std::collections::HashSet;

use serde_json::Value;

use crate::{Error, Listing, Result, parse};

/// Limits and checks of one walk.
#[derive(Clone, Copy)]
pub(crate) struct Paging {
    /// Stop after this many items.
    pub(crate) limit: usize,
    /// Defensive cap: a misbehaving server must not page forever.
    pub(crate) max_pages: usize,
    /// An empty page that asks the visitor to sign in means the session is gone (library lists).
    pub(crate) detect_sign_in: bool,
}

/// Collects the items of every page, without repeats, until the list ends or a limit is hit.
///
/// `fetch(None)` must return the first page and `fetch(Some(token))` the page after `token`.
/// `Listing::truncated` is true when the walk stopped with pages still pending.
pub(crate) fn collect_pages<T>(
    mut fetch: impl FnMut(Option<&str>) -> Result<Value>,
    extract: impl Fn(&Value) -> Vec<T>,
    key: impl Fn(&T) -> String,
    next_token: impl Fn(&Value) -> Option<String>,
    paging: Paging,
) -> Result<Listing<T>> {
    let mut items: Vec<T> = Vec::new();
    let mut seen_items = HashSet::new();
    let mut seen_tokens = HashSet::new();
    let mut pages = 0;

    let mut answer = fetch(None)?;
    loop {
        pages += 1;

        let page = extract(&answer);
        // An empty page only means "signed out" when it asks for a session *and* the shelf
        // the list reads is missing: a library that happens to be empty still answers with
        // its (empty) shelf, while stray sign-in buttons show up anywhere.
        if paging.detect_sign_in
            && page.is_empty()
            && parse::needs_sign_in(&answer)
            && !parse::has_library_shelf(&answer)
        {
            return Err(Error::SignedOut);
        }
        for item in page {
            if !seen_items.insert(key(&item)) {
                continue;
            }
            if items.len() >= paging.limit {
                return Ok(Listing {
                    items,
                    truncated: true,
                });
            }
            items.push(item);
        }

        let Some(token) = next_token(&answer) else {
            return Ok(Listing {
                items,
                truncated: false,
            });
        };
        // At the limit with a page still pending, or a server that hands out the same token
        // again, or too many pages: the list is cut short.
        if items.len() >= paging.limit
            || pages >= paging.max_pages
            || !seen_tokens.insert(token.clone())
        {
            return Ok(Listing {
                items,
                truncated: true,
            });
        }

        answer = fetch(Some(&token))?;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::Song;

    fn fixture(raw: &str) -> Value {
        serde_json::from_str(raw).expect("fixture is valid JSON")
    }

    fn library_pages() -> (Value, Value) {
        (
            fixture(include_str!("../tests/fixtures/library_songs.json")),
            fixture(include_str!("../tests/fixtures/library_songs_next.json")),
        )
    }

    /// The token the second library fixture points to; its page is empty in the tests.
    const FIXTURE_LAST_TOKEN: &str = "ANON_LIKED_SONGS_PAGE_3";

    const NO_LIMITS: Paging = Paging {
        limit: 10_000,
        max_pages: 200,
        detect_sign_in: true,
    };

    #[test]
    fn a_library_list_follows_its_continuation() {
        let (first, next) = library_pages();
        let expected_first = parse::songs_in_page(&first).len();
        let expected_next = parse::songs_in_page(&next).len();
        assert!(expected_first > 0 && expected_next > 0);

        let mut requested = Vec::new();
        let listing = collect_pages(
            |token| {
                requested.push(token.map(str::to_string));
                Ok(match token {
                    None => first.clone(),
                    Some(token) if token == FIXTURE_LAST_TOKEN => json!({}),
                    Some(_) => next.clone(),
                })
            },
            parse::songs_in_page,
            |song| song.video_id.clone(),
            parse::continuation,
            NO_LIMITS,
        )
        .unwrap();

        assert_eq!(listing.items.len(), expected_first + expected_next);
        assert!(!listing.truncated);
        assert_eq!(requested.len(), 3);
        assert_eq!(requested[0], None);
        assert!(requested[1].is_some());
        assert_eq!(requested[2].as_deref(), Some(FIXTURE_LAST_TOKEN));
    }

    #[test]
    fn hitting_the_item_limit_marks_the_list_as_truncated() {
        let (first, next) = library_pages();
        let listing = collect_pages(
            |token| {
                Ok(if token.is_some() {
                    next.clone()
                } else {
                    first.clone()
                })
            },
            parse::songs_in_page,
            |song| song.video_id.clone(),
            parse::continuation,
            Paging {
                limit: 2,
                ..NO_LIMITS
            },
        )
        .unwrap();
        assert_eq!(listing.items.len(), 2);
        assert!(listing.truncated);
    }

    fn walk_with_limit(limit: usize) -> Listing<Song> {
        let (first, next) = library_pages();
        collect_pages(
            |token| {
                Ok(match token {
                    None => first.clone(),
                    Some(token) if token == FIXTURE_LAST_TOKEN => json!({}),
                    Some(_) => next.clone(),
                })
            },
            parse::songs_in_page,
            |song| song.video_id.clone(),
            parse::continuation,
            Paging { limit, ..NO_LIMITS },
        )
        .unwrap()
    }

    #[test]
    fn a_limit_above_the_list_size_is_not_truncated() {
        let (first, next) = library_pages();
        let total = parse::songs_in_page(&first).len() + parse::songs_in_page(&next).len();
        let listing = walk_with_limit(total + 1);
        assert_eq!(listing.items.len(), total);
        assert!(!listing.truncated);
    }

    #[test]
    fn reaching_the_limit_with_a_page_pending_counts_as_truncated() {
        // The walk does not fetch one more page just to find out whether it is empty.
        let (first, next) = library_pages();
        let total = parse::songs_in_page(&first).len() + parse::songs_in_page(&next).len();
        let listing = walk_with_limit(total);
        assert_eq!(listing.items.len(), total);
        assert!(listing.truncated);
    }

    #[test]
    fn a_token_that_repeats_ends_the_walk() {
        let (first, _) = library_pages();
        let mut calls = 0;
        let listing = collect_pages(
            |_| {
                calls += 1;
                Ok(first.clone())
            },
            parse::songs_in_page,
            |song| song.video_id.clone(),
            parse::continuation,
            NO_LIMITS,
        )
        .unwrap();
        // First page, then the page after its token (same answer, same token): stop.
        assert_eq!(calls, 2);
        assert!(listing.truncated);
        assert_eq!(listing.items.len(), parse::songs_in_page(&first).len());
    }

    #[test]
    fn the_page_cap_stops_an_endless_list() {
        let mut counter = 0;
        let listing = collect_pages(
            |_| {
                counter += 1;
                Ok(json!({ "n": counter }))
            },
            |answer| vec![answer["n"].as_u64().unwrap()],
            |n| n.to_string(),
            |answer| Some(format!("token-{}", answer["n"])),
            Paging {
                max_pages: 5,
                ..NO_LIMITS
            },
        )
        .unwrap();
        assert_eq!(listing.items.len(), 5);
        assert!(listing.truncated);
        assert_eq!(counter, 5);
    }

    #[test]
    fn a_signed_out_library_page_is_an_error() {
        let page = fixture(include_str!("../tests/fixtures/library_signed_out.json"));
        let result = collect_pages(
            |_| Ok(page.clone()),
            parse::songs_in_page,
            |song| song.video_id.clone(),
            parse::continuation,
            NO_LIMITS,
        );
        assert!(matches!(result, Err(Error::SignedOut)));
    }

    #[test]
    fn an_empty_library_with_a_stray_sign_in_button_is_empty_not_signed_out() {
        // The page asks to sign in somewhere in its chrome, but its shelf is there (just with
        // no songs): the session is fine, the library is empty.
        let page = fixture(include_str!("../tests/fixtures/library_empty.json"));
        assert!(parse::needs_sign_in(&page), "the trap is really there");
        assert!(parse::has_library_shelf(&page), "the empty shelf is there");
        assert!(parse::songs_in_page(&page).is_empty());
        let listing = collect_pages(
            |_| Ok(page.clone()),
            parse::songs_in_page,
            |song| song.video_id.clone(),
            parse::continuation,
            NO_LIMITS,
        )
        .expect("an empty library is not a session problem");
        assert!(listing.items.is_empty());
        assert!(!listing.truncated);
    }

    #[test]
    fn a_failing_page_is_reported() {
        let (first, _) = library_pages();
        let result = collect_pages(
            |token| match token {
                None => Ok(first.clone()),
                Some(_) => Err(Error::Network("boom".to_string())),
            },
            parse::songs_in_page,
            |song| song.video_id.clone(),
            parse::continuation,
            NO_LIMITS,
        );
        assert!(matches!(result, Err(Error::Network(_))));
    }

    // --- playlists -----------------------------------------------------------------------

    fn playlist_walk(pages: &[Value]) -> (Listing<crate::PlaylistTrack>, usize) {
        let mut requested = 0;
        let listing = collect_pages(
            |token| {
                requested += 1;
                let index = match token {
                    None => 0,
                    Some(token) => {
                        pages
                            .iter()
                            .position(|page| {
                                parse::playlist_continuation(page).as_deref() == Some(token)
                            })
                            .expect("a token from one of the fixtures")
                            + 1
                    }
                };
                Ok(pages[index].clone())
            },
            parse::playlist_tracks,
            |track| {
                track
                    .set_video_id
                    .clone()
                    .unwrap_or_else(|| track.song.video_id.clone())
            },
            parse::playlist_continuation,
            Paging {
                detect_sign_in: false,
                ..NO_LIMITS
            },
        )
        .unwrap();
        (listing, requested)
    }

    #[test]
    fn a_long_playlist_is_read_across_all_its_pages() {
        let pages = [
            fixture(include_str!("../tests/fixtures/playlist_long_page1.json")),
            fixture(include_str!("../tests/fixtures/playlist_long_page2.json")),
            fixture(include_str!("../tests/fixtures/playlist_long_page3.json")),
        ];
        let per_page: Vec<usize> = pages
            .iter()
            .map(|page| parse::playlist_tracks(page).len())
            .collect();
        assert!(per_page.iter().all(|n| *n > 0), "{per_page:?}");

        let (listing, requested) = playlist_walk(&pages);
        assert_eq!(requested, 3);
        assert_eq!(listing.items.len(), per_page.iter().sum::<usize>());
        assert!(!listing.truncated);
    }

    #[test]
    fn related_sections_are_not_followed_as_playlist_pages() {
        // This page only has a section-level continuation, which loads recommendations.
        let page = fixture(include_str!("../tests/fixtures/playlist_related_only.json"));
        assert!(
            parse::continuation(&page).is_some(),
            "the trap is really there"
        );
        assert_eq!(parse::playlist_continuation(&page), None);

        let (listing, requested) = playlist_walk(std::slice::from_ref(&page));
        assert_eq!(requested, 1);
        assert!(!listing.truncated);
        assert_eq!(listing.items.len(), parse::playlist_tracks(&page).len());
    }
}
