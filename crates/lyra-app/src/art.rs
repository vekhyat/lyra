//! Artwork: fetched with `Catalog::image` and decoded on workers, kept as Rune `Pixels` in a
//! small LRU, with each image's dominant colours. Mock mode has no images; views then draw a
//! gradient placeholder from `Artwork::bg_color` (see `ui::art`).

use std::collections::{HashMap, VecDeque};

use lyra_core::Artwork;
use rune::Pixels;

use crate::backend::Backend;
use crate::theme::Palette;

/// Card and row artwork, in pixels (2× a 180 pt card).
pub const SMALL: u32 = 360;
/// Heroes and full-screen Now Playing.
pub const LARGE: u32 = 600;
const CAP: usize = 96;

pub struct Art {
    pub px: Pixels,
    pub palette: Palette,
}

/// A decoded image, built on a worker and turned into `Pixels` on the UI thread.
pub struct Decoded {
    side: u32,
    rgba: Vec<u8>,
    palette: Palette,
}

#[derive(Default)]
enum Slot {
    #[default]
    Empty,
    Loading,
    Ready(Art),
    Missing,
}

#[derive(Default)]
struct Entry {
    small: Slot,
    large: Slot,
}

impl Entry {
    fn slot(&self, large: bool) -> &Slot {
        if large { &self.large } else { &self.small }
    }

    fn slot_mut(&mut self, large: bool) -> &mut Slot {
        if large {
            &mut self.large
        } else {
            &mut self.small
        }
    }

    fn best(&self) -> Option<&Art> {
        match (&self.large, &self.small) {
            (Slot::Ready(a), _) | (_, Slot::Ready(a)) => Some(a),
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct ArtCache {
    /// Keyed by `Artwork::url_template` so lookups need zero string formatting or allocation.
    map: HashMap<String, Entry>,
    /// Finished entries, least recently requested first.
    order: VecDeque<String>,
}

impl ArtCache {
    /// Marks `template` at size `px` as wanted. True when the caller should fetch it; a repeat
    /// request for a ready image only refreshes its place in the LRU.
    pub fn claim(&mut self, template: &str, px: u32) -> bool {
        let large = px >= LARGE;
        if let Some(entry) = self.map.get_mut(template) {
            // Never downgrade: if the large variant is already ready, satisfy small requests too.
            if !large && matches!(entry.large, Slot::Ready(_)) {
                touch_order(&mut self.order, template);
                return false;
            }
            return match entry.slot(large) {
                Slot::Empty => {
                    *entry.slot_mut(large) = Slot::Loading;
                    true
                }
                Slot::Ready(_) => {
                    touch_order(&mut self.order, template);
                    false
                }
                Slot::Loading | Slot::Missing => false,
            };
        }
        let mut entry = Entry::default();
        *entry.slot_mut(large) = Slot::Loading;
        self.map.insert(template.to_string(), entry);
        true
    }

    pub fn finish(&mut self, template: String, px: u32, decoded: Option<Decoded>) {
        let large = px >= LARGE;
        // A slow thumbnail may finish after its large replacement.
        if !large
            && self
                .map
                .get(&template)
                .is_some_and(|e| matches!(e.large, Slot::Ready(_)))
        {
            return;
        }
        let slot = match decoded {
            Some(d) => {
                let px = Pixels::new();
                px.set(d.side, d.side, d.rgba);
                Slot::Ready(Art {
                    px,
                    palette: d.palette,
                })
            }
            None => Slot::Missing,
        };
        let entry = self.map.entry(template.clone()).or_default();
        let drop_small = large && matches!(slot, Slot::Ready(_));
        *entry.slot_mut(large) = slot;
        // Once the large image is ready, release the smaller buffer (~518 KB) immediately.
        if drop_small {
            entry.small = Slot::Empty;
        }
        // A failed fetch used to stay in the map forever and not count toward the cap.
        // Remembering it lets a later visit retry once the failure has been evicted,
        // and a second finish of the same cover cannot evict the image it just stored.
        remember(&mut self.order, &mut self.map, template);
    }

    /// The best decoded image for `art`, large first. Zero allocations.
    pub fn get(&self, art: Option<&Artwork>) -> Option<&Art> {
        let art = art.filter(|a| !a.url_template.is_empty())?;
        self.map.get(&art.url_template)?.best()
    }

    /// The palette to tint with: the image's own colours once decoded, Apple's hints before.
    pub fn palette(&self, art: Option<&Artwork>) -> Palette {
        self.get(art)
            .map(|a| a.palette)
            .unwrap_or_else(|| Palette::from_artwork(art))
    }
}

fn touch_order(order: &mut VecDeque<String>, key: &str) {
    if let Some(i) = order.iter().position(|u| u == key)
        && let Some(u) = order.remove(i)
    {
        order.push_back(u);
    }
}

fn remember(order: &mut VecDeque<String>, map: &mut HashMap<String, Entry>, key: String) {
    order.retain(|existing| existing != &key);
    order.push_back(key);
    while order.len() > CAP {
        let Some(old) = order.pop_front() else {
            break;
        };
        if order.iter().any(|kept| kept == &old) {
            continue;
        }
        map.remove(&old);
    }
}

/// Worker side: bytes → square RGBA → palette.
pub fn fetch(be: &Backend, template: &str, url: &str, side: u32) -> Option<Decoded> {
    #[cfg(feature = "real")]
    if !be.mock
        && let Some(bytes) = lyra_player::download_store()
            .ok()
            .and_then(|store| store.artwork(template))
        && let Some(decoded) = decode(&bytes, side)
    {
        return Some(decoded);
    }
    let _ = template;
    let bytes = match be.catalog.image(url) {
        Ok(b) => b,
        Err(_) => return None,
    };
    decode(&bytes, side)
}

fn decode(bytes: &[u8], side: u32) -> Option<Decoded> {
    let rgba =
        rune::image::raster_rgba_cover(bytes, side, rune::image::ImageLimits::default()).ok()?;
    let palette = dominant(&rgba);
    Some(Decoded {
        side,
        rgba,
        palette,
    })
}

/// Dominant colours: the mean colour (background) and the strongest hue bucket weighted by
/// chroma and brightness (accent).
pub fn dominant(rgba: &[u8]) -> Palette {
    let mut mean = [0u64; 3];
    let mut n = 0u64;
    let mut buckets = [[0f64; 4]; 12];
    for &[r, g, b, a] in rgba.as_chunks::<4>().0.iter().step_by(7) {
        if a < 128 {
            continue;
        }
        mean[0] += r as u64;
        mean[1] += g as u64;
        mean[2] += b as u64;
        n += 1;
        let (rf, gf, bf) = (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
        let max = rf.max(gf).max(bf);
        let min = rf.min(gf).min(bf);
        let chroma = max - min;
        if chroma < 0.12 || max < 0.18 {
            continue;
        }
        let hue = if max == rf {
            ((gf - bf) / chroma).rem_euclid(6.0)
        } else if max == gf {
            (bf - rf) / chroma + 2.0
        } else {
            (rf - gf) / chroma + 4.0
        } * 60.0;
        let w = chroma * chroma * max;
        let bin = &mut buckets[((hue / 30.0) as usize).min(11)];
        bin[0] += rf * w;
        bin[1] += gf * w;
        bin[2] += bf * w;
        bin[3] += w;
    }
    if n == 0 {
        return Palette::default();
    }
    let bg = [
        (mean[0] / n) as u8,
        (mean[1] / n) as u8,
        (mean[2] / n) as u8,
    ];
    let best = buckets
        .iter()
        .max_by(|a, b| a[3].total_cmp(&b[3]))
        .copied()
        .unwrap_or_default();
    let accent = if best[3] > 0.0 {
        [
            (best[0] / best[3] * 255.0) as u8,
            (best[1] / best[3] * 255.0) as u8,
            (best[2] / best[3] * 255.0) as u8,
        ]
    } else {
        bg
    };
    Palette::from_rgb(bg, accent)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};

    use super::{ArtCache, CAP, Decoded, Entry, LARGE, SMALL, Slot, remember};
    use crate::theme::Palette;

    #[test]
    fn a_failed_fetch_is_not_retried_until_it_is_evicted() {
        let mut cache = ArtCache::default();
        assert!(cache.claim("https://example.test/miss/{w}x{h}.jpg", SMALL));
        assert!(!cache.claim("https://example.test/miss/{w}x{h}.jpg", SMALL));
        cache.finish("https://example.test/miss/{w}x{h}.jpg".into(), SMALL, None);
        assert!(
            !cache.claim("https://example.test/miss/{w}x{h}.jpg", SMALL),
            "a miss must not refetch on every claim"
        );
        for i in 0..CAP {
            let tpl = format!("https://example.test/{i}/{{w}}x{{h}}.jpg");
            assert!(cache.claim(&tpl, SMALL));
            cache.finish(tpl, SMALL, None);
        }
        assert!(
            cache.claim("https://example.test/miss/{w}x{h}.jpg", SMALL),
            "an evicted miss should be fetched again"
        );
    }

    #[test]
    fn finishing_the_same_url_twice_does_not_drop_it_early() {
        let mut map = HashMap::new();
        let mut order = VecDeque::new();
        let missing = || Entry {
            small: Slot::Missing,
            large: Slot::Empty,
        };
        remember(&mut order, &mut map, "https://example.test/a.jpg".into());
        map.insert("https://example.test/a.jpg".into(), missing());
        remember(&mut order, &mut map, "https://example.test/a.jpg".into());
        assert_eq!(
            order
                .iter()
                .filter(|url| url.as_str() == "https://example.test/a.jpg")
                .count(),
            1
        );
        for i in 0..CAP - 1 {
            let url = format!("https://example.test/{i}.jpg");
            map.insert(url.clone(), missing());
            remember(&mut order, &mut map, url);
        }
        assert!(
            map.contains_key("https://example.test/a.jpg"),
            "the refreshed url should survive until it is actually the oldest"
        );
    }

    #[test]
    fn late_thumbnail_does_not_repopulate_a_replaced_buffer() {
        let mut cache = ArtCache::default();
        let image = || {
            Some(Decoded {
                side: 1,
                rgba: vec![255; 4],
                palette: Palette::default(),
            })
        };
        assert!(cache.claim("cover", SMALL));
        assert!(cache.claim("cover", LARGE));
        cache.finish("cover".into(), LARGE, image());
        cache.finish("cover".into(), SMALL, image());
        assert!(matches!(cache.map["cover"].small, Slot::Empty));
        assert!(matches!(cache.map["cover"].large, Slot::Ready(_)));
    }

    #[test]
    fn large_upgrade_releases_small_buffer_and_serves_both_sizes() {
        let mut cache = ArtCache::default();
        let tpl = "https://example.test/cover/{w}x{h}.jpg";
        let dummy = |side| {
            Some(Decoded {
                side,
                rgba: vec![255; (side * side * 4) as usize],
                palette: Palette::default(),
            })
        };
        assert!(cache.claim(tpl, SMALL));
        cache.finish(tpl.into(), SMALL, dummy(4));
        assert!(matches!(cache.map[tpl].small, Slot::Ready(_)));

        assert!(cache.claim(tpl, LARGE));
        cache.finish(tpl.into(), LARGE, dummy(8));
        assert!(matches!(cache.map[tpl].large, Slot::Ready(_)));
        assert!(
            matches!(cache.map[tpl].small, Slot::Empty),
            "small buffer should be released once large is ready"
        );
        assert!(
            !cache.claim(tpl, SMALL),
            "ready large image satisfies subsequent small claims"
        );
    }
}
