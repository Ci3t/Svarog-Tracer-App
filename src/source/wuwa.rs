//! WuWa Tracker HTML parser — port of reference/wuwaAdaptiveParser.ts.
//!
//! Next.js RSC pages embed the pity histogram as escaped JSON:
//!   {\"histogram\":{\"1\":N,...,\"80\":N},...\"label\":\"5✦ Pulls per Pity\"}
//! followed (within 2000 chars) by
//!   {\"label\":\"5✦ Pulls\",\"rarity\":5,\"itemNameHistogram\":{\"Name\":N,...}}
//!
//! buildWuWaStats (:224): rolls sorted ascending; chance[roll] is the
//! CONDITIONAL rate count[roll] / sum(count[roll..=max]) ("P(pull at N |
//! reached N)"); total_pulls_5 = histogram sum; count_win/lose stay 0.
//! parseWuWaHTML_Adaptive (:277): try v5_rsc, v3_heuristic, v1_current,
//! v2_nextdata in order; first result passing validateWuWaData (:22) wins.

use std::collections::BTreeMap;

use regex::Regex;

use crate::model::{BannerItem, BannerStats, Game};

pub fn url(id: &str) -> String {
    crate::config::url(crate::model::Game::WuWa, id)
}

type Histogram = BTreeMap<String, u64>;
type Items = BTreeMap<String, u64>;

struct WuWaStats {
    pulls: BTreeMap<u32, u64>,
    chance: BTreeMap<u32, f64>,
    total_pulls_5: u64,
    items: Vec<BannerItem>,
}

/// buildWuWaStats (wuwaAdaptiveParser.ts:224).
fn build_wuwa_stats(histogram: &Histogram, items: Option<&Items>) -> WuWaStats {
    let mut entries: Vec<(u32, u64)> = histogram
        .iter()
        .filter_map(|(key, count)| key.parse::<u32>().ok().map(|roll| (roll, *count)))
        .collect();
    entries.sort_by_key(|(roll, _)| *roll);

    let histogram_sum: u64 = entries.iter().map(|(_, count)| count).sum();
    let mut pulls = BTreeMap::new();
    let mut chance = BTreeMap::new();
    let mut remaining = histogram_sum;
    for (roll, count) in &entries {
        pulls.insert(*roll, *count);
        chance.insert(
            *roll,
            if remaining > 0 {
                *count as f64 / remaining as f64
            } else {
                0.0
            },
        );
        remaining -= count;
    }

    // Items sorted by count descending; ties keep map order (JS sorts a
    // plain array, Rust a stable sort — same for distinct counts).
    let final_items = items
        .map(|items| {
            let mut list: Vec<BannerItem> = items
                .iter()
                .map(|(name, count)| BannerItem {
                    name: name.clone(),
                    count: *count,
                })
                .filter(|item| item.count > 0)
                .collect();
            list.sort_by(|a, b| b.count.cmp(&a.count));
            list
        })
        .unwrap_or_default();

    WuWaStats {
        pulls,
        chance,
        total_pulls_5: histogram_sum,
        items: final_items,
    }
}

/// validateWuWaData (wuwaAdaptiveParser.ts:22).
fn validate(stats: &WuWaStats) -> bool {
    if stats.pulls.len() < 50 {
        return false;
    }
    let total = stats.total_pulls_5;
    if total == 0 {
        return false;
    }
    let histogram_sum: u64 = stats.pulls.values().sum();
    if histogram_sum.abs_diff(total) > 1 {
        return false;
    }
    if stats.chance.len() != stats.pulls.len() {
        return false;
    }
    if stats
        .chance
        .values()
        .any(|value| !value.is_finite() || *value < 0.0 || *value > 1.0)
    {
        return false;
    }
    true
}

/// parseHistogramContent (wuwaAdaptiveParser.ts:130): unescape `\"` then
/// JSON.parse; retry with the raw content if that fails.
fn parse_histogram_content(content: &str) -> Option<Histogram> {
    let cleaned = content.replace("\\\"", "\"");
    if let Ok(map) = serde_json::from_str::<Histogram>(&format!("{{{cleaned}}}")) {
        return Some(map);
    }
    serde_json::from_str::<Histogram>(&format!("{{{content}}}")).ok()
}

/// extractItemHistogram (wuwaAdaptiveParser.ts:147).
fn extract_item_histogram(region: &str) -> Option<Items> {
    let re = Regex::new(r#"\\"?itemNameHistogram\\"?:\s*\{([^}]+)\}"#).ok()?;
    let caps = re.captures(region)?;
    let cleaned = caps[1].replace("\\\"", "\"");
    serde_json::from_str::<Items>(&format!("{{{cleaned}}}")).ok()
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, mut index: usize) -> usize {
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn slice_after(text: &str, from: usize, length: usize) -> &str {
    let start = floor_char_boundary(text, from.min(text.len()));
    let end = ceil_char_boundary(text, (from + length).min(text.len()));
    &text[start..end]
}

/// parseStrategy_v5 (wuwaAdaptiveParser.ts:82): RSC streaming format.
fn parse_strategy_v5(html: &str) -> Option<WuWaStats> {
    let block_re = Regex::new(
        r#"\{\\+"histogram\\":\s*\{((?:\\"?\d+\\"?:\d+,?)+)\}[^}]{0,500}\\"label\\":\s*\\"5[^"\\]*Pulls per Pity\\""#,
    )
    .ok()?;
    if let Some(caps) = block_re.captures(html) {
        let histogram = parse_histogram_content(&caps[1])?;
        let block_end = caps.get(0).map_or(html.len(), |m| m.end());
        let items = extract_item_histogram(slice_after(html, block_end, 2000));
        return Some(build_wuwa_stats(&histogram, items.as_ref()));
    }

    // Fallback: find the label, search the previous 5000 chars for the
    // closest histogram object (the LAST match), items after the label.
    let label_re = Regex::new(r#"\\"label\\":\\"5[^"\\]{0,5}Pulls per Pity\\""#).ok()?;
    let label = label_re.find(html)?;
    let region_start = floor_char_boundary(html, label.start().saturating_sub(5000));
    let region_end = ceil_char_boundary(html, (label.start() + 100).min(html.len()));
    let region = &html[region_start..region_end];
    let hist_re = Regex::new(r#"\\"histogram\\":\{((?:\\"?\d+\\"?:\d+,?)+)\}"#).ok()?;
    let last = hist_re.captures_iter(region).last()?;
    let histogram = parse_histogram_content(&last[1])?;
    let items = extract_item_histogram(slice_after(html, label.start(), 2000));
    Some(build_wuwa_stats(&histogram, items.as_ref()))
}

/// parseStrategy_v3 (wuwaAdaptiveParser.ts:186): heuristic large object with
/// numeric keys 1..70, unescaped or escaped.
fn parse_strategy_v3(html: &str) -> Option<WuWaStats> {
    let patterns = [
        r#"\{"1":\d+,"2":\d+[^}]{400,},"70":\d+[^}]{0,200}\}"#,
        r#"\{\\"1\\":\d+,\\"2\\":\d+[^}]{400,},\\"70\\":\d+[^}]{0,200}\}"#,
    ];
    for pattern in patterns {
        let Ok(re) = Regex::new(pattern) else {
            continue;
        };
        let Some(caps) = re.captures(html) else {
            continue;
        };
        let cleaned = caps[0].replace("\\\"", "\"");
        let Ok(data) = serde_json::from_str::<Histogram>(&cleaned) else {
            continue;
        };
        // JS truthiness: data['1'] && data['70'] (non-zero numbers).
        let one = data.get("1").is_some_and(|value| *value > 0);
        let seventy = data.get("70").is_some_and(|value| *value > 0);
        if data.len() >= 60 && one && seventy {
            return Some(build_wuwa_stats(&data, None));
        }
    }
    None
}

/// parseStrategy_v1 (wuwaAdaptiveParser.ts:171): legacy format.
fn parse_strategy_v1(html: &str) -> Option<WuWaStats> {
    let hist_re =
        Regex::new(r#"\{\\"histogram\\":\{([^}]+)\}[^}]*\\"label\\":\\"5✦ Pulls per Pity\\""#)
            .ok()?;
    let caps = hist_re.captures(html)?;
    let histogram = parse_histogram_content(&caps[1])?;
    let char_re = Regex::new(r#"\\"itemNameHistogram\\":\{([^}]+)\}"#).ok()?;
    let items = char_re
        .captures(html)
        .and_then(|caps| parse_histogram_content(&caps[1]));
    Some(build_wuwa_stats(&histogram, items.as_ref()))
}

/// parseStrategy_v2 (wuwaAdaptiveParser.ts:186): __NEXT_DATA__ script tag.
fn parse_strategy_v2(html: &str) -> Option<WuWaStats> {
    let re = Regex::new(r#"(?s)<script id="__NEXT_DATA__"[^>]*>(.*?)</script>"#).ok()?;
    let caps = re.captures(html)?;
    let data: serde_json::Value = serde_json::from_str(&caps[1]).ok()?;
    let page_props = data.get("props")?.get("pageProps")?;
    let stats = page_props
        .get("stats")
        .or_else(|| page_props.get("bannerStats"))?;
    let histogram: Histogram = serde_json::from_value(stats.get("histogram")?.clone()).ok()?;
    // stats.characters || stats.items: only an object map is usable by
    // buildWuWaStats (arrays would parse to NaN counts and be dropped).
    let items: Option<Items> = [stats.get("characters"), stats.get("items")]
        .into_iter()
        .flatten()
        .find_map(|value| serde_json::from_value::<Items>(value.clone()).ok());
    Some(build_wuwa_stats(&histogram, items.as_ref()))
}

/// parseWuWaHTML_Adaptive (wuwaAdaptiveParser.ts:277), minus the localStorage
/// strategy cache (no browser here).
fn parse_adaptive(html: &str) -> Option<WuWaStats> {
    for strategy in [
        parse_strategy_v5,
        parse_strategy_v3,
        parse_strategy_v1,
        parse_strategy_v2,
    ] {
        if let Some(stats) = strategy(html)
            && validate(&stats)
        {
            return Some(stats);
        }
    }
    None
}

/// Display name of a wuwatracker page: the og:title banner portion, before
/// the ` | Global Statistics | ...` suffix (`&amp;` decoded). Used for newly
/// discovered IDs — the static config only covers banners it knows about.
/// Returns `None` when the page carries no usable og:title.
pub fn og_title(html: &str) -> Option<String> {
    const NEEDLE: &str = "og:title\" content=\"";
    let start = html.find(NEEDLE)? + NEEDLE.len();
    let end = html[start..].find('"')? + start;
    let name = html[start..end].split(" | ").next()?.trim().to_string();
    // og:title carries HTML entities; decode the ones wuwatracker emits so
    // card titles read as words, not markup. `&amp;` last so `&amp;#39;`
    // decodes to the literal `&#39;`, not to `'`.
    let name = name
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    if name.is_empty() || is_chrome_title(&name) {
        None
    } else {
        Some(name)
    }
}

/// wuwatracker answers 200 with a chrome title for every ID that is not a
/// banner ("Global Statistics | Wuthering Waves Resource & Companion App |
/// WuWa Tracker"), so a 404 never ends a probe. A real banner page prefixes
/// its og:title with the banner names. Without rejecting the chrome title
/// the discovery probe accepted every probed ID as a "Global Statistics"
/// banner (the junk saved-list bug).
pub fn is_chrome_title(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "global statistics" | "wuwa tracker" | "wuthering waves"
    )
}

/// Ordered named strategies for WuWa stats (NOTES.md "WuWa stats
/// strategies"). The list stays open: a future source (a published JSON
/// snapshot, a restored RPC route) is one entry at the front.
///
/// (a) `embedded_histogram` - the pity histogram embedded in the page HTML
///     (the old RSC method; still works for cached and older pages).
/// (b) `client_rpc` - the page's own client-side data request
///     (`/api/v1/rpc`). BLOCKED as of 2026-12-21, not implemented: the
///     endpoint 404s on every route probed (including routes that answered
///     401 before), there is no public stats procedure, and the stats page's
///     stats subtree is a `NEXT_HTTP_ERROR_FALLBACK;404` error. Nothing to
///     call without faking it; documented in STATUS.md.
/// (c) `server_totals` - aggregate totals a page may still server-render
///     without a histogram (`totalUsers`, `pullsFiveStar`, ...). No chart:
///     the UI shows the totals cards and one muted "Pity chart not
///     available right now" line instead of a red error.
pub const STRATEGY_EMBEDDED: &str = "embedded_histogram";
pub const STRATEGY_SERVER_TOTALS: &str = "server_totals";

/// Aggregate totals a WuWa page may still server-render without a histogram.
/// Only fields that really exist are parsed; nothing is invented.
pub struct WuWaTotals {
    pub users: u64,
    pub total_pulls_5: u64,
    /// Extra totals beyond users and 5-star pulls, in source order.
    pub extra: Vec<(String, u64)>,
}

/// One aggregate field from the page. The RSC payload escapes JSON
/// (`totalUsers\":214145`); plain JSON (`"totalUsers":214145`) is accepted
/// too. `None` when the field is absent.
fn total_field(html: &str, field: &str) -> Option<u64> {
    let pattern = format!(r#"{field}\\?"?\s*:\s*(\d+)"#);
    let re = Regex::new(&pattern).ok()?;
    re.captures(html)?.get(1)?.as_str().parse().ok()
}

/// Strategy (c): the aggregate totals that remain server-rendered on a page
/// whose histogram is gone. `None` when the page carries no totals at all -
/// the live Dec-2026 pages carry none (the stats subtree is a 404 error
/// fallback), so those become the empty partial state, not an error.
pub fn parse_totals(html: &str) -> Option<WuWaTotals> {
    let users = total_field(html, "totalUsers").unwrap_or(0);
    let total_pulls_5 = total_field(html, "pullsFiveStar").unwrap_or(0);
    let mut extra = Vec::new();
    if let Some(count) = total_field(html, "pullsFourStar") {
        extra.push(("Total 4*".to_string(), count));
    }
    if let Some(count) = total_field(html, "pullsThreeStar") {
        extra.push(("Total 3*".to_string(), count));
    }
    if users == 0 && total_pulls_5 == 0 && extra.is_empty() {
        return None;
    }
    Some(WuWaTotals {
        users,
        total_pulls_5,
        extra,
    })
}

fn full_stats(id: &str, stats: WuWaStats) -> BannerStats {
    BannerStats {
        game: Game::WuWa,
        banner_id: id.trim().to_string(),
        total_pulls_5: stats.total_pulls_5,
        users: 0,
        count_win_5: 0,
        count_lose_5: 0,
        pulls: stats.pulls,
        chance: stats.chance,
        items: stats.items,
        histogram_available: true,
        extra_totals: Vec::new(),
    }
}

fn partial_stats(id: &str, totals: WuWaTotals) -> BannerStats {
    BannerStats {
        game: Game::WuWa,
        banner_id: id.trim().to_string(),
        total_pulls_5: totals.total_pulls_5,
        users: totals.users,
        count_win_5: 0,
        count_lose_5: 0,
        pulls: BTreeMap::new(),
        chance: BTreeMap::new(),
        items: Vec::new(),
        histogram_available: false,
        extra_totals: totals.extra,
    }
}

/// Parse with named-strategy bookkeeping: the result plus the strategy that
/// produced it (`None` when every strategy failed). The fetch worker logs
/// strategy changes from this (NOTES.md); plain [`parse`] keeps the
/// single-result behaviour every other caller uses.
pub fn parse_with_strategy(
    id: &str,
    html: &str,
) -> (Result<BannerStats, String>, Option<&'static str>) {
    // (a) The histogram embedded in the page (old RSC method).
    if let Some(stats) = parse_adaptive(html) {
        return (Ok(full_stats(id, stats)), Some(STRATEGY_EMBEDDED));
    }
    // (c) Aggregate totals without a histogram.
    if let Some(totals) = parse_totals(html) {
        return (Ok(partial_stats(id, totals)), Some(STRATEGY_SERVER_TOTALS));
    }
    // A real banner page (og:title) with nothing to show: not an error. The
    // UI's partial state explains it ("Pity chart not available right now").
    if og_title(html).is_some() {
        return (
            Ok(partial_stats(
                id,
                WuWaTotals {
                    users: 0,
                    total_pulls_5: 0,
                    extra: Vec::new(),
                },
            )),
            None,
        );
    }
    (
        Err(
            "WuWa: could not extract the pity histogram from wuwatracker.com HTML \
             (all parser strategies failed)"
                .to_string(),
        ),
        None,
    )
}

pub fn parse(id: &str, raw: &str) -> Result<BannerStats, String> {
    parse_with_strategy(id, raw).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{self, Symbols};
    use crate::model::{BannerType, detect_lucky_peaks};

    const SAMPLE: &str = include_str!("../../tests/fixtures/wuwa.html");

    fn parsed() -> BannerStats {
        parse("100038", SAMPLE).expect("sample parses")
    }

    #[test]
    fn og_title_extracts_banner_name() {
        assert_eq!(
            og_title(SAMPLE).as_deref(),
            Some("Lucilla & Cartethyia"),
            "og:title banner portion, suffix stripped, &amp; decoded"
        );
    }

    #[test]
    fn og_title_missing_returns_none() {
        assert_eq!(og_title("<html><head></head></html>"), None);
    }

    /// Regression: wuwatracker serves HTTP 200 plus this chrome title for
    /// every non-banner ID; the probe must treat it as a miss, not a banner.
    #[test]
    fn og_title_generic_stats_page_is_none() {
        let html = "<meta property=\"og:title\" content=\"Global Statistics | Wuthering Waves Resource &amp; Companion App | WuWa Tracker\"/>";
        assert_eq!(og_title(html), None);
        assert!(is_chrome_title("Global Statistics"));
        assert!(!is_chrome_title("Lucilla & Cartethyia"));
    }

    /// Regression: wuwatracker og:title carries HTML entities; card names
    /// must read as words, not markup.
    #[test]
    fn og_title_decodes_html_entities() {
        let html = "<meta property=\"og:title\" content=\"Azure Oath, Firstlight&#x27;s Herald &amp; Frost | Global Statistics | wuwatracker\">";
        assert_eq!(
            og_title(html).as_deref(),
            Some("Azure Oath, Firstlight's Herald & Frost")
        );
    }

    #[test]
    fn url_format() {
        assert_eq!(
            url("100038"),
            "https://wuwatracker.com/tracker/stats/100038"
        );
    }

    #[test]
    fn parses_real_sample_values() {
        let stats = parsed();
        assert_eq!(stats.game, Game::WuWa);
        assert_eq!(stats.banner_id, "100038");
        // v5_rsc strategy: 80 rolls, histogram sum is the total.
        assert_eq!(stats.pulls.len(), 80);
        assert_eq!(stats.total_pulls_5, 239731);
        assert_eq!(stats.pulls.get(&1), Some(&2071));
        assert_eq!(stats.pulls.get(&22), Some(&1626));
        assert_eq!(stats.pulls.get(&70), Some(&18033));
        assert_eq!(stats.pulls.get(&80), Some(&13));
        // Conditional chance: count[roll] / sum(count[roll..=80]).
        assert!(
            (stats.chance.get(&1).copied().unwrap_or(0.0) - 0.008638849377010066).abs() < 1e-15
        );
        assert!(
            (stats.chance.get(&22).copied().unwrap_or(0.0) - 0.00810738040865984).abs() < 1e-15
        );
        assert!(
            (stats.chance.get(&70).copied().unwrap_or(0.0) - 0.20775106277577446).abs() < 1e-15
        );
        assert_eq!(stats.chance.get(&80), Some(&1.0));
        // WuWa reports no users / 50-50 data.
        assert_eq!(stats.users, 0);
        assert_eq!(stats.count_win_5, 0);
        assert_eq!(stats.count_lose_5, 0);
        assert_eq!(stats.win_rate(), None);
        assert_eq!(stats.median_roll(), 67);
        assert!((stats.soft_pity_rate() - 3.460962495463665).abs() < 1e-9);
    }

    #[test]
    fn item_list_sorted_by_count_desc() {
        let stats = parsed();
        assert_eq!(stats.items.len(), 7);
        assert_eq!(stats.items[0].name, "Lucilla");
        assert_eq!(stats.items[0].count, 137973);
        assert_eq!(stats.items[1].name, "Cartethyia");
        assert_eq!(stats.items[6].name, "Encore");
        assert_eq!(stats.items[6].count, 15607);
        for pair in stats.items.windows(2) {
            assert!(pair[0].count >= pair[1].count);
        }
    }

    #[test]
    fn pity_window_character_and_weapon() {
        let stats = parsed();
        let window = stats.pity_window();
        assert_eq!(window.banner_type, BannerType::Character);
        assert_eq!(
            (
                window.soft_pity_start,
                window.soft_pity_end,
                window.hard_pity
            ),
            (70, 80, 80)
        );

        let mut weapon = parsed();
        weapon.banner_id = "200038".into();
        let window = weapon.pity_window();
        assert_eq!(window.banner_type, BannerType::Weapon);
        assert_eq!((window.soft_pity_start, window.hard_pity), (63, 80));
    }

    #[test]
    fn wuwa_shortcut_peaks() {
        // selectWuWaShortcutPeaks: one peak per window (1-10, 24-31,
        // 70..73) plus hard pity 80. Computed by porting the reference.
        let stats = parsed();
        let peaks = detect_lucky_peaks(&stats);
        let rolls: Vec<u32> = peaks.iter().map(|peak| peak.roll).collect();
        assert_eq!(rolls, vec![7, 26, 73, 80]);
        assert_eq!(
            peaks
                .last()
                .and_then(|peak| stats.chance.get(&peak.roll))
                .copied(),
            Some(1.0)
        );
        for peak in &peaks {
            assert_eq!(
                peak.count,
                stats.pulls.get(&peak.roll).copied().unwrap_or(0)
            );
        }
    }

    #[test]
    fn summary_string_format() {
        let stats = parsed();
        let text = format::summary(&stats, Symbols { star: "*" });
        assert!(text.contains("Warp Analyzer — WuWa #100038"), "{text}");
        assert!(text.contains("Total 5*: 239731"), "{text}");
        assert!(!text.contains("Users:"), "{text}");
        assert!(!text.contains("win rate"), "{text}");
        assert!(text.contains("Median roll: 67"), "{text}");
        assert!(text.contains("Soft pity rate (75-80): 3.46%"), "{text}");
        assert!(text.contains("Lucky peaks:"), "{text}");
        // Peaks below the hard-pity cutoff 80: 7, 26, 73 -> digits.
        assert!(text.contains("Shortcut: 7 6 3"), "{text}");
    }

    #[test]
    fn challenge_page_is_readable_error() {
        let err = parse("100038", "<html><body>Access denied</body></html>").unwrap_err();
        assert!(err.contains("WuWa:"), "{err}");
        assert!(err.contains("all parser strategies failed"), "{err}");
    }

    /// A real banner page after the Dec-2026 site update: og:title present,
    /// chart labels as i18n strings, no histogram and no totals anywhere
    /// (the stats subtree is a 404 error fallback). Not an error: an empty
    /// partial state the UI explains with one muted line.
    #[test]
    fn site_change_page_is_partial_not_error() {
        let html = r#"<html><head>
<meta property="og:title" content="Aem Skill Issue | Global Statistics | WuWa Tracker"/>
<meta property="og:image" content="https://wuwatracker.com/img/og/tracker-stats.png"/>
</head><body><script>self.__next_f.push([1,"..."])</script>
<span>rarity_pulls_per_pity</span></body></html>"#;
        let (result, strategy) = parse_with_strategy("100046", html);
        let stats = result.expect("a real banner page is never an error");
        assert!(!stats.histogram_available);
        assert_eq!(stats.total_pulls_5, 0);
        assert_eq!(stats.users, 0);
        assert!(strategy.is_none(), "no strategy produced stats: {strategy:?}");
    }

    /// A page that still server-renders the aggregate totals (older pages,
    /// or the site restoring them): totals parse without a histogram, the
    /// UI shows them as cards instead of a red error.
    #[test]
    fn totals_only_page_parses_to_partial_with_totals() {
        let html = r#"<html><head>
<meta property="og:title" content="Aem Skill Issue | Global Statistics | WuWa Tracker"/>
</head><body><script>self.__next_f.push([1,"{\"totalUsers\":21915,\"pullsFiveStar\":32413,\"pullsFourStar\":199424,\"pullsThreeStar\":1417487}"])</script>
</body></html>"#;
        let (result, strategy) = parse_with_strategy("100046", html);
        let stats = result.expect("totals parse without a histogram");
        assert!(!stats.histogram_available);
        assert_eq!(strategy, Some(STRATEGY_SERVER_TOTALS));
        assert_eq!(stats.users, 21915);
        assert_eq!(stats.total_pulls_5, 32413);
        assert_eq!(
            stats.extra_totals,
            vec![
                ("Total 4*".to_string(), 199424),
                ("Total 3*".to_string(), 1417487),
            ]
        );
    }

    /// The embedded-histogram strategy (a) still reports itself: the sample
    /// parses to full stats with the strategy named for the change log.
    #[test]
    fn embedded_histogram_page_reports_strategy() {
        let (result, strategy) = parse_with_strategy("100038", SAMPLE);
        let stats = result.expect("sample parses");
        assert!(stats.histogram_available);
        assert_eq!(strategy, Some(STRATEGY_EMBEDDED));
    }

    /// A changed or corrupted response format gives a readable result, not a
    /// panic: broken histogram JSON falls through to whatever else the page
    /// carries (totals here), and a page with nothing readable is the empty
    /// partial state when og:title exists.
    #[test]
    fn corrupted_histogram_falls_through_no_panic() {
        let html = r#"<html><head>
<meta property="og:title" content="Broken Banner | Global Statistics | WuWa Tracker"/>
</head><body><script>self.__next_f.push([1,"{\"histogram\":{\"1\":,,,\"label\":\"5✦ Pulls per Pity\"}"])</script>
<span class="totalUsers">21915</span><span class="pullsFiveStar">32413</span>
</body></html>"#;
        let (result, strategy) = parse_with_strategy("100046", html);
        let stats = result.expect("readable fallback, never a panic");
        assert!(!stats.histogram_available);
        // The span-wrapped totals are not the JSON shape the strategy
        // documents, so they do not parse: the empty partial stands.
        assert_eq!(stats.total_pulls_5, 0);
        assert!(strategy.is_none());
    }
}
