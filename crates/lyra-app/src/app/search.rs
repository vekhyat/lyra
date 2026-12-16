//! Search queries, live suggestions, and recent search history.

use lyra_core::{Item, SearchResults, SearchSuggestions};
use rune::TextEdit;

use super::{Load, Lyra, Page};

const RECENT_SEARCH_LIMIT: usize = 8;

/// Newest query first. Blank input is ignored. A repeat moves to the front.
fn remember_search(recent: &mut Vec<String>, query: &str) {
    let query = query.trim();
    if query.is_empty() {
        return;
    }
    recent.retain(|saved| !saved.eq_ignore_ascii_case(query));
    recent.insert(0, query.to_string());
    recent.truncate(RECENT_SEARCH_LIMIT);
}

impl Lyra {
    // ── Search ──────────────────────────────────────────────────────────────

    /// The field changed: live suggestions (debounced) and results (debounced longer).
    pub fn on_query_changed(&mut self) {
        let q = self.query.text.trim().to_string();
        if q.is_empty() {
            self.suggestions = SearchSuggestions::default();
            self.results = Load::Idle;
            self.results_for.clear();
            self.suggest.cancel();
            self.searcher.cancel();
            return;
        }
        if self.sync {
            let list = self.be.catalog.suggest(&q).unwrap_or_default();
            self.store_suggestions(list);
            self.apply_results(
                q.clone(),
                self.be.catalog.search(&q).map_err(|e| e.to_string()),
            );
            return;
        }
        let epoch = self.catalog_gen;
        let cat = self.be.catalog.clone();
        self.suggest.request(q.clone(), move |q| {
            let list = cat.suggest(&q).unwrap_or_default();
            (epoch, q, list)
        });
        self.search_now(false);
    }

    pub fn search_now(&mut self, immediate: bool) {
        let q = self.query.text.trim().to_string();
        if q.is_empty() {
            return;
        }
        if immediate {
            self.note_search(&q);
        }
        if matches!(self.results, Load::Idle) || immediate {
            self.results = Load::Loading;
        }
        if self.sync || immediate {
            let r = self.be.catalog.clone();
            let epoch = self.catalog_gen;
            self.spawn(
                "search",
                move |_| {
                    let res = r.search(&q).map_err(|e| e.to_string());
                    (epoch, q, res)
                },
                |s, (epoch, q, res)| s.accept_search(epoch, q, res),
            );
            return;
        }
        let epoch = self.catalog_gen;
        let cat = self.be.catalog.clone();
        self.searcher.request(q, move |q| {
            let r = cat.search(&q).map_err(|e| e.to_string());
            (epoch, q, r)
        });
    }

    pub fn clear_recent_searches(&mut self) {
        if self.recent_searches.is_empty() {
            return;
        }
        self.recent_searches.clear();
        self.save_soon();
    }

    pub fn remove_recent_search(&mut self, query: &str) {
        let before = self.recent_searches.len();
        self.recent_searches.retain(|saved| saved != query);
        if self.recent_searches.len() != before {
            self.save_soon();
        }
    }

    /// Remembers the query on the Search page once the user acts on its results: opens or
    /// plays one, or leaves the page with them on screen. Half-typed queries whose results
    /// never arrived are not kept.
    pub(super) fn note_search_in_use(&mut self) {
        if self.page != Page::Search {
            return;
        }
        let q = self.query.text.trim().to_string();
        if !q.is_empty() && self.results_for == q {
            self.note_search(&q);
        }
    }

    /// Remembers a submitted query. Live typing does not call this.
    fn note_search(&mut self, query: &str) {
        let before = self.recent_searches.clone();
        remember_search(&mut self.recent_searches, query);
        if self.recent_searches != before {
            self.save_soon();
        }
    }

    pub fn pick_suggestion(&mut self, text: &str) {
        self.query = TextEdit::new(text);
        self.query.set_caret(text.len());
        self.suggestions = SearchSuggestions::default();
        self.search_focused = false;
        self.search_now(true);
    }

    fn accept_search(&mut self, epoch: u64, q: String, r: Result<SearchResults, String>) -> bool {
        if epoch != self.catalog_gen {
            return false;
        }
        self.apply_results(q, r);
        true
    }

    /// Open or play a top-result row from the suggestion dropdown.
    pub fn open_suggestion(&mut self, item: &Item) {
        let q = self.query.text.trim().to_string();
        self.note_search(&q);
        self.suggestions = SearchSuggestions::default();
        self.search_focused = false;
        let matched = format!("art:suggest:{}", item.id());
        self.open_item(item, matched);
    }

    fn store_suggestions(&mut self, list: SearchSuggestions) {
        for item in &list.top {
            self.want_art(item.artwork(), crate::art::SMALL);
        }
        self.suggestions = list;
    }

    pub fn apply_results(&mut self, q: String, r: Result<SearchResults, String>) {
        if q != self.query.text.trim() {
            return;
        }
        match r {
            Ok(res) => {
                for i in &res.top {
                    self.want_art(i.artwork(), crate::art::SMALL);
                }
                for a in &res.albums {
                    self.want_art(a.artwork.as_ref(), crate::art::SMALL);
                }
                for art in res
                    .songs
                    .iter()
                    .take(5)
                    .map(|t| &t.artwork)
                    .chain(res.playlists.iter().map(|p| &p.artwork))
                    .chain(res.artists.iter().map(|a| &a.artwork))
                {
                    self.want_art(art.as_ref(), crate::art::SMALL);
                }
                self.results = Load::Ready(res);
                self.results_for = q;
            }
            Err(e) => {
                self.note_session_text(&e);
                self.results = Load::Failed(e);
            }
        }
    }

    /// Drains `Latest` answers; true when the view changed.
    pub fn drain_search(&mut self) -> bool {
        let mut changed = false;
        if let Some((epoch, q, list)) = self.suggest.take()
            && epoch == self.catalog_gen
            && q == self.query.text.trim()
        {
            self.store_suggestions(list);
            changed = true;
        }
        if let Some((epoch, q, r)) = self.searcher.take()
            && epoch == self.catalog_gen
        {
            self.apply_results(q, r);
            changed = true;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use lyra_core::EqualizerPreset;
    use rune::TextEdit;

    use super::*;
    use crate::app::Saved;
    use crate::backend::Backend;

    fn player() -> Lyra {
        let mut app = Lyra::new(Backend::mock(), Saved::default());
        app.sync = true;
        app
    }

    #[test]
    fn recent_searches_keep_the_latest_eight_and_move_repeats_forward() {
        let mut recent = Vec::new();
        remember_search(&mut recent, "  Daft Punk ");
        remember_search(&mut recent, "daft punk");
        assert_eq!(recent, ["daft punk"]);
        for i in 0..10 {
            remember_search(&mut recent, &format!("q{i}"));
        }
        assert_eq!(recent.len(), 8);
        assert_eq!(recent[0], "q9");
        assert!(!recent.iter().any(|query| query == "daft punk"));
        remember_search(&mut recent, " ");
        assert_eq!(recent[0], "q9");
    }

    #[test]
    fn submitted_search_is_remembered_and_typing_is_not() {
        let mut lyra = Lyra::new(Backend::mock(), Saved::default());
        lyra.sync = true;
        lyra.query = TextEdit::new("neon");
        lyra.search_now(false);
        assert!(lyra.recent_searches.is_empty());
        lyra.search_now(true);
        assert_eq!(lyra.recent_searches, ["neon"]);
        let bare: Saved = serde_json::from_str("{}").unwrap();
        assert!(bare.recent_searches.is_empty());
        assert!(bare.output_device.is_none());
        assert!(!bare.equalizer.enabled);
        assert_eq!(bare.equalizer.preset, EqualizerPreset::Flat);
    }

    #[test]
    fn opening_a_result_remembers_the_query_but_half_typed_text_is_not_kept() {
        let mut app = player();
        app.go(Page::Search);
        app.query = TextEdit::new("dua");
        app.results_for = "du".into();
        app.go(Page::Home);
        assert!(
            app.recent_searches.is_empty(),
            "results for the query never showed"
        );

        app.go(Page::Search);
        app.query = TextEdit::new("dua lipa");
        app.on_query_changed();
        assert_eq!(app.results_for, "dua lipa");
        app.go(Page::Album("album-0".into()));
        assert_eq!(app.recent_searches, ["dua lipa"]);

        app.remove_recent_search("dua lipa");
        assert!(app.recent_searches.is_empty());
    }

    #[test]
    fn a_late_search_failure_does_not_clobber_another_query() {
        let mut app = player();
        app.query = TextEdit::new("daft");
        app.results = Load::Loading;
        assert!(!app.accept_search(
            app.catalog_gen.wrapping_add(1),
            "daft".into(),
            Err("offline".into())
        ));
        assert!(matches!(app.results, Load::Loading));
        assert!(app.accept_search(app.catalog_gen, "other".into(), Err("offline".into())));
        assert!(
            matches!(app.results, Load::Loading),
            "a failure for a query the field no longer shows replaced the results"
        );
        assert!(app.accept_search(app.catalog_gen, "daft".into(), Err("offline".into())));
        assert!(matches!(app.results, Load::Failed(_)));
    }
}
