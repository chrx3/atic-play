//! Where the search looks: every source at once, or just one.
//!
//! With "Todo" each source gets its own request and the results come back as they are ready; this
//! module holds the logic that does not need the app: which sources a scope asks, how the answers
//! are put together (in the order of the sources, not the order they arrive) and what a source
//! that failed does to the rest, which is nothing.

use play_provider::{ProviderError, SearchResults};

/// Where the search looks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SearchScope {
    /// Every source that has a catalog.
    #[default]
    All,
    /// One source, by its id.
    Source(String),
}

impl SearchScope {
    /// What the settings keep: nothing is "Todo".
    pub fn from_saved(saved: Option<&str>) -> Self {
        saved
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map_or(Self::All, |id| Self::Source(id.to_string()))
    }

    pub fn saved(&self) -> Option<String> {
        match self {
            Self::All => None,
            Self::Source(id) => Some(id.clone()),
        }
    }

    /// The sources this scope asks, in the order of the hub. A source that is no longer there
    /// (removed or turned off since the choice was made) widens the search to all of them rather
    /// than leaving it with nothing to ask.
    pub fn targets(&self, searchable: &[String]) -> Vec<String> {
        match self {
            Self::Source(id) if searchable.contains(id) => vec![id.clone()],
            _ => searchable.to_vec(),
        }
    }

    /// The scope as it applies now: the source of a choice that is gone reads as "Todo".
    pub fn effective(&self, searchable: &[String]) -> Self {
        match self {
            Self::Source(id) if !searchable.contains(id) => Self::All,
            other => other.clone(),
        }
    }
}

/// What one source answered.
#[derive(Clone, Debug)]
pub struct Part {
    pub source: String,
    pub result: Result<SearchResults, ProviderError>,
}

/// What the search page shows with the answers that are in.
#[derive(Debug, PartialEq)]
pub enum Merged {
    /// Nothing to show yet: the sources that answered had no results and others are still working.
    Loading,
    Ready(SearchResults),
    /// Every source failed: the error of the first one, in the order of the sources.
    Failed(ProviderError),
}

/// Puts the answers together: the results of each source one after the other, in the order of
/// `order`. A source that failed adds nothing and hides nothing; the page only fails when none of
/// them answered. While some are still working (`pending`), the results that are in already show,
/// but "no results" waits for the last one.
pub fn merge(order: &[String], parts: &[Part], pending: usize) -> Merged {
    let mut merged = SearchResults::default();
    let mut answered = false;
    let mut first_error: Option<ProviderError> = None;
    for source in order {
        let Some(part) = parts.iter().find(|part| &part.source == source) else {
            continue;
        };
        match &part.result {
            Ok(results) => {
                answered = true;
                merged.songs.extend(results.songs.iter().cloned());
                merged.albums.extend(results.albums.iter().cloned());
                merged.artists.extend(results.artists.iter().cloned());
                merged.playlists.extend(results.playlists.iter().cloned());
            }
            Err(error) => {
                first_error.get_or_insert_with(|| error.clone());
            }
        }
    }
    if !merged.is_empty() {
        Merged::Ready(merged)
    } else if pending > 0 {
        Merged::Loading
    } else if answered {
        Merged::Ready(merged)
    } else {
        Merged::Failed(first_error.unwrap_or(ProviderError::Unsupported))
    }
}

/// The sources that failed while others answered, in the order of the sources: what the toast
/// "No se pudo buscar en …" names. Empty when everyone failed (the page says so itself) or nobody
/// did.
pub fn failed_sources<'a>(order: &'a [String], parts: &[Part]) -> Vec<&'a str> {
    let failed: Vec<&str> = order
        .iter()
        .filter(|source| {
            parts
                .iter()
                .any(|part| &part.source == *source && part.result.is_err())
        })
        .map(String::as_str)
        .collect();
    if failed.len() == order.len() {
        return Vec::new();
    }
    failed
}

/// The suggestions of the first source that has any: a source that cannot suggest answers
/// `Unsupported` and the next one is asked; anything else (a list, or a real failure) is the answer.
pub fn first_suggestions(
    order: &[String],
    mut ask: impl FnMut(&str) -> Result<Vec<String>, ProviderError>,
) -> Result<Vec<String>, ProviderError> {
    for source in order {
        match ask(source) {
            Err(ProviderError::Unsupported) => continue,
            answer => return answer,
        }
    }
    Err(ProviderError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;
    use play_provider::{AlbumCard, Track};

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| id.to_string()).collect()
    }

    fn songs(source: &str, titles: &[&str]) -> Part {
        Part {
            source: source.into(),
            result: Ok(SearchResults {
                songs: titles
                    .iter()
                    .map(|title| Track {
                        id: format!("{source}:{title}"),
                        title: title.to_string(),
                        ..Track::default()
                    })
                    .collect(),
                albums: vec![AlbumCard { id: format!("{source}:album"), ..AlbumCard::default() }],
                ..SearchResults::default()
            }),
        }
    }

    fn failed(source: &str, error: ProviderError) -> Part {
        Part { source: source.into(), result: Err(error) }
    }

    fn titles(merged: &Merged) -> Vec<String> {
        match merged {
            Merged::Ready(results) => results.songs.iter().map(|song| song.id.clone()).collect(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_scope_asks_one_source_or_all_of_them() {
        let all = ids(&["ytm", "casa", "disco"]);
        assert_eq!(SearchScope::All.targets(&all), all);
        assert_eq!(SearchScope::Source("casa".into()).targets(&all), ["casa"]);
        // A source that is gone widens the search instead of emptying it.
        assert_eq!(SearchScope::Source("vieja".into()).targets(&all), all);
        assert_eq!(SearchScope::Source("vieja".into()).effective(&all), SearchScope::All);
        assert_eq!(SearchScope::Source("casa".into()).effective(&all), SearchScope::Source("casa".into()));
        assert!(SearchScope::All.targets(&[]).is_empty());
    }

    #[test]
    fn the_scope_round_trips_through_the_settings() {
        assert_eq!(SearchScope::from_saved(None), SearchScope::All);
        assert_eq!(SearchScope::from_saved(Some("  ")), SearchScope::All);
        assert_eq!(SearchScope::from_saved(Some("casa")), SearchScope::Source("casa".into()));
        assert_eq!(SearchScope::All.saved(), None);
        assert_eq!(SearchScope::Source("casa".into()).saved().as_deref(), Some("casa"));
    }

    #[test]
    fn results_come_in_the_order_of_the_sources_not_of_the_answers() {
        let order = ids(&["ytm", "casa"]);
        // Casa answered first.
        let parts = [songs("casa", &["b1", "b2"]), songs("ytm", &["a1"])];
        let merged = merge(&order, &parts, 0);
        assert_eq!(titles(&merged), ["ytm:a1", "casa:b1", "casa:b2"]);
        let Merged::Ready(results) = merged else { unreachable!() };
        assert_eq!(
            results.albums.iter().map(|album| album.id.as_str()).collect::<Vec<_>>(),
            ["ytm:album", "casa:album"]
        );
    }

    #[test]
    fn one_source_failing_does_not_hide_the_others() {
        let order = ids(&["ytm", "casa"]);
        let parts = [
            failed("ytm", ProviderError::Network("sin red".into())),
            songs("casa", &["b1"]),
        ];
        assert_eq!(titles(&merge(&order, &parts, 0)), ["casa:b1"]);
        assert_eq!(failed_sources(&order, &parts), ["ytm"]);
        // The other way round, too.
        let parts = [songs("ytm", &["a1"]), failed("casa", ProviderError::Unavailable("caído".into()))];
        assert_eq!(titles(&merge(&order, &parts, 0)), ["ytm:a1"]);
        assert_eq!(failed_sources(&order, &parts), ["casa"]);
    }

    #[test]
    fn the_page_fails_only_when_every_source_did_with_the_first_error_in_order() {
        let order = ids(&["ytm", "casa"]);
        let parts = [
            failed("casa", ProviderError::Network("b".into())),
            failed("ytm", ProviderError::Unavailable("a".into())),
        ];
        assert_eq!(merge(&order, &parts, 0), Merged::Failed(ProviderError::Unavailable("a".into())));
        // Everybody failed: the page says so, there is nothing for a toast to add.
        assert!(failed_sources(&order, &parts).is_empty());
        assert_eq!(merge(&[], &[], 0), Merged::Failed(ProviderError::Unsupported));
    }

    #[test]
    fn nothing_is_reported_empty_while_a_source_is_still_working() {
        let order = ids(&["ytm", "casa"]);
        let empty = Part { source: "casa".into(), result: Ok(SearchResults::default()) };
        // One answered with nothing, the other has not answered: still waiting.
        assert_eq!(merge(&order, &[empty.clone()], 1), Merged::Loading);
        // A failure while the other works is not a verdict either.
        let down = failed("casa", ProviderError::Network("x".into()));
        assert_eq!(merge(&order, &[down], 1), Merged::Loading);
        // The one that is slow brings results: they show without waiting for anybody else.
        let slow = songs("ytm", &["a1"]);
        assert_eq!(titles(&merge(&order, &[empty.clone(), slow], 0)), ["ytm:a1"]);
        assert_eq!(titles(&merge(&order, &[songs("ytm", &["a1"])], 1)), ["ytm:a1"]);
        // Everybody answered with nothing: now it is "no results".
        let also_empty = Part { source: "ytm".into(), result: Ok(SearchResults::default()) };
        assert_eq!(merge(&order, &[empty, also_empty], 0), Merged::Ready(SearchResults::default()));
    }

    #[test]
    fn suggestions_come_from_the_first_source_that_can_give_them() {
        let order = ids(&["casa", "ytm", "disco"]);
        let mut asked = Vec::new();
        let answer = first_suggestions(&order, |source| {
            asked.push(source.to_string());
            match source {
                "casa" => Err(ProviderError::Unsupported),
                _ => Ok(vec!["amber".to_string()]),
            }
        });
        assert_eq!(answer, Ok(vec!["amber".to_string()]));
        assert_eq!(asked, ["casa", "ytm"]);
        // A real failure is the answer: it does not fall through to a source the user did not rank first.
        let broken = first_suggestions(&order, |_| Err(ProviderError::Network("x".into())));
        assert_eq!(broken, Err(ProviderError::Network("x".into())));
        assert_eq!(first_suggestions(&order, |_| Err(ProviderError::Unsupported)), Err(ProviderError::Unsupported));
        assert_eq!(first_suggestions(&[], |_| Ok(Vec::new())), Err(ProviderError::Unsupported));
    }
}
