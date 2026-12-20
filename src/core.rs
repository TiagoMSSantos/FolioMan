//! Pure logic for folioman: types, formatting, market/trend/inflation math.
//! No network here — all I/O lives in `fetch.rs`. Read-only, never trades.
//! Acronyms (CAGR, NUPL, SMA, GICS, R², CdA, …): see the Glossary in README.md.

use chrono::{Datelike, Duration, NaiveDate};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// label -> calendar days back. `Quote.perf` is a Vec aligned to THIS order, so anything reading a
/// leg must go through `picks::perf_pct` (label lookup) — a raw `perf[i]` breaks silently when a
/// horizon is inserted.
pub const HORIZONS: &[(&str, i64)] = &[
    ("1D", 1),
    ("1W", 7),
    ("1M", 30),
    ("3M", 91),
    ("6M", 182),
    ("1Y", 365),
    ("2Y", 730),
    ("5Y", 1825),
    ("8Y", 2920),
    ("10Y", 3650),
    ("20Y", 7300),
];

/// Certificados de Aforro: base = clamp(Euribor3M × `mult` + `spread`, 0, `cap`); a permanence
/// premium (NOT capped) is added on top per holding year, read from `premium`'s bands.
///
/// Every figure below comes from IGCP's per-series ficha técnica or the Portaria that created the
/// series. To re-check any of them, the ground truth is IGCP's monthly per-series rate sheet
/// (`igcp.pt/.../Taxa_Anual_<S>+PP.pdf`) — it publishes the rate actually being paid, so it catches
/// a wrong formula here in one subtraction.
pub struct CaSeries {
    pub name: &'static str,
    /// Multiplier on Euribor 3M. 0.60 for Série B, whose rate is `0,60 × TBA` — and TBA is the SAME
    /// "média da Euribor a 3 meses dos últimos 10 dias úteis" the newer series index to, so one
    /// field spans both shapes. 1.0 for C-F. (B was `0,80 × TBA` until DL 172-B/86 art. 15.º b).)
    ///
    /// None = IGCP publishes no rate formula for the series at all (Série A, whose ficha only says
    /// its terms follow pre-1986 Série B). Base and every gain cell then print unknown. Do NOT
    /// invent one to fill the row: `fetch.rs` already warns that a hand-entered rate silently
    /// poisons this table, and a guess is worse than a fetch failure because nothing downstream
    /// can tell it apart from a real number.
    pub mult: Option<f64>,
    pub spread: f64,
    /// None = no documented cap (Série B). 0.60 × Euribor has never come near one.
    pub cap: Option<f64>,
    /// (first holding year, percentage points), ascending — the last band that has started wins.
    /// Year 1 earns base only, unless a band starts at 1.
    ///
    /// Replaced a `premium_early`/`premium_late` pair that held exactly two tiers. C's ladder has
    /// six and F's has five, so the pair could not describe either: it stopped F at +0.50 where the
    /// real ladder climbs to +1.75 by year 14, understating F's 20Y by ~21 points.
    pub premium: &'static [(i64, f64)],
    /// None = never matures, lives until redeemed (A and B). Everything else ends — and the gain
    /// columns deliberately run past it, see `ca_cumulative_gain`.
    pub prazo_years: Option<i64>,
    pub note: &'static str,
}

/// Oldest first; the one you can still subscribe today (F) is last. A-E are all closed to new
/// subscription and stay because you may still HOLD one — and because the table's job is comparing
/// what each series pays, not only what is on sale.
pub const CA_SERIES: &[CaSeries] = &[
    // DL 43.454 (30 Dec 1960), closed Jul 1986. IGCP still names A in its monthly rate notices but
    // publishes no formula for it, so the row is honest unknowns rather than a plausible number.
    CaSeries { name: "A", mult: None, spread: 0.0, cap: None, premium: &[], prazo_years: None, note: "rate not published" },
    // DL 172-B/86 (30 Jun 1986), closed by Portaria 73-A/2008. No maturity — B lives until redeemed.
    // Single band because every surviving B was subscribed by Jan 2008 and so is 18+ years old:
    // IGCP's own ficha says "all certificates present the maximum bonus, i.e. 2%". This models what
    // B pays NOW, which is what the table asks; it is not B's historical ladder.
    CaSeries { name: "B", mult: Some(0.60), spread: 0.0, cap: None, premium: &[(1, 2.00)], prazo_years: None, note: "0,60×TBA · no maturity" },
    // Portaria 230-A/2009 era, subscribable to 2015. Last one matured in 2025, which is why IGCP's
    // rate notices list A, B, D, E, F and no C. Kept as the historical row it now is.
    CaSeries { name: "C", mult: Some(1.0), spread: 1.0, cap: Some(3.5), premium: &[(2, 0.50), (3, 0.75), (4, 1.00), (8, 1.25), (9, 1.50), (10, 2.50)], prazo_years: Some(10), note: "MATURED 2025" },
    // Portaria 17-B/2015, closed by Portaria 329-A/2017. IDENTICAL terms to E by law: 329-A/2017
    // says E "mantêm as condições financeiras" of D and only moved subscription to digital-only. If
    // these two rows ever diverge, one of them has been edited without a source.
    CaSeries { name: "D", mult: Some(1.0), spread: 1.0, cap: Some(3.5), premium: &[(2, 0.50), (6, 1.00)], prazo_years: Some(10), note: "closed Oct 2017" },
    CaSeries { name: "E", mult: Some(1.0), spread: 1.0, cap: Some(3.5), premium: &[(2, 0.50), (6, 1.00)], prazo_years: Some(10), note: "closed Jun 2023" },
    // Portaria 149-A/2023. The only series still open, and the only one whose prazo is 15y.
    CaSeries { name: "F", mult: Some(1.0), spread: 0.0, cap: Some(2.5), premium: &[(2, 0.25), (6, 0.50), (10, 1.00), (12, 1.50), (14, 1.75)], prazo_years: Some(15), note: "open" },
];

/// Premium in force during holding year `y` (1-based): the last band that has started, 0 before the
/// first. Bands are half a dozen entries, so a reverse scan is the whole algorithm.
fn ca_premium(bands: &[(i64, f64)], y: i64) -> f64 {
    bands.iter().rev().find(|(from, _)| y >= *from).map_or(0.0, |(_, p)| *p)
}

/// Compact "+0.50→+2.50%" for a ladder, "+2.00%" for a flat one, "—" for none.
pub fn ca_premium_range(bands: &[(i64, f64)]) -> String {
    match bands {
        [] => "—".to_string(),
        [(_, p)] => format!("+{p:.2}%"),
        [(_, lo), .., (_, hi)] => format!("+{lo:.2}→+{hi:.2}%"),
    }
}

/// Cumulative % gain on €1 held for `years` whole years, compounding each holding year's
/// rate = base + that year's permanence premium.
/// note: annual compounding, ignores intra-year capitalisation — close enough for a
/// footer estimate, and Euribor (so base) drifts anyway. Assumes today's base holds.
///
/// DELIBERATELY keeps compounding past the series' `prazo_years`. Every series except A and B
/// matures inside 20 years (C/D/E at 10, F at 15), so their 20Y cell is NOT money anyone collects —
/// it is what the series' terms would pay if they ran that long. The PRAZO column beside it is what
/// tells the reader which cells are real. Truncating instead was considered and declined; changing
/// it is a display decision, not a bug fix.
pub fn ca_cumulative_gain(base: f64, premium: &[(i64, f64)], years: i64) -> f64 {
    let mut factor = 1.0;
    for y in 1..=years {
        factor *= 1.0 + (base + ca_premium(premium, y)) / 100.0;
    }
    (factor - 1.0) * 100.0
}

/// (#315) Série E's best case as a flat %/yr: its cap plus its top bonus band (3.5 + 1.00 = 4.5). E never pays it past
/// its 10y prazo; the buy lane's hurdle assumes it does, forever. Read by the ci-settings pin, `backtest` and `sim`.
pub fn serie_e_best_pct() -> f64 {
    let e = CA_SERIES.iter().find(|s| s.name == "E").expect("Série E is a CA_SERIES row");
    e.cap.expect("Série E is capped") + e.premium.last().map_or(0.0, |b| b.1)
}

/// (#315) €1 compounded at [`serie_e_best_pct`] for `years` (fractional years fine).
pub fn serie_e_multiple(years: f64) -> f64 {
    (1.0 + serie_e_best_pct() / 100.0).powf(years)
}

/// (#315) How many held-book multiples over `years` strictly beat [`serie_e_multiple`]. Equal is not a win.
pub fn beats_serie_e(multiples: &[f64], years: f64) -> usize {
    let hurdle = serie_e_multiple(years);
    multiples.iter().filter(|m| **m > hurdle).count()
}

/// Yahoo ticker suffix -> market country (listing venue, not legal domicile).
fn suffix_country(suf: &str) -> Option<&'static str> {
    Some(match suf {
        "DE" | "F" => "Germany", "L" => "UK", "PA" => "France", "AS" => "Netherlands",
        "MI" => "Italy", "MC" => "Spain", "SW" => "Switzerland", "VI" => "Austria",
        "LS" => "Portugal", "BR" => "Belgium", "HE" => "Finland", "ST" => "Sweden",
        "OL" => "Norway", "CO" => "Denmark", "IR" => "Ireland", "TO" => "Canada",
        "HK" => "Hong Kong", "T" => "Japan", "AX" => "Australia", "SA" => "Brazil",
        "NS" => "India", "SS" => "China", "SZ" => "China", "KS" => "South Korea",
        _ => return None,
    })
}

/// (#112) Yahoo ticker suffix -> the currency that venue QUOTES in. Deliberately a second table over
/// the same suffixes rather than a country -> currency map on top of `suffix_country`: the two answer
/// different questions (Sweden and Denmark are EU and are not euro; many venues share EUR), and a hop
/// through country would make the euro bloc look like a coincidence instead of a fact. Kept adjacent
/// to `suffix_country` for the same reason `EU_MARKETS` below is — an edit to either literal sees the
/// other, and a venue added to one and not the other reads as a country with no currency.
///
/// GBp (LSE pence) is NOT spelled here: it is the same EXPOSURE as GBP, and this table answers what a
/// EUR holder's FX risk is, not what unit the ticker prints in.
fn suffix_currency(suf: &str) -> Option<&'static str> {
    Some(match suf {
        "DE" | "F" | "PA" | "AS" | "MI" | "MC" | "VI" | "LS" | "BR" | "HE" | "IR" => "EUR",
        "L" => "GBP", "SW" => "CHF", "ST" => "SEK", "OL" => "NOK", "CO" => "DKK",
        "TO" => "CAD", "HK" => "HKD", "T" => "JPY", "AX" => "AUD", "SA" => "BRL",
        "NS" => "INR", "SS" | "SZ" => "CNY", "KS" => "KRW",
        _ => return None,
    })
}

/// (#112) The currency a listing trades in, from its ticker alone. No suffix = a US line = USD, the
/// same assumption [`market_of`] makes. `None` is an UNRECOGNISED venue, printed as
/// unknown rather than guessed: a wrong currency here is silently a wrong FX exposure, and the
/// currency-mix footer would rather show a `?` slice than a confident lie.
///
/// Ticker-derived on purpose. Yahoo's `quote_currency` is the better answer for a row we hold a
/// [`Quote`] for, and the caller uses it there — this exists for a fund's HOLDINGS, which arrive as
/// bare symbols with no quote attached.
pub fn listing_currency(sym: &str) -> Option<&'static str> {
    match sym.rsplit_once('.') {
        Some((_, suffix)) => suffix_currency(suffix),
        None => Some("USD"),
    }
}

/// EU member states, spelled exactly as `suffix_country` above spells them (kept adjacent so an edit
/// to either literal sees the other). This is the Art. 40.º-A CIRS set: dividends from a company
/// resident in an EU state meeting the Parent-Subsidiary Directive conditions are englobados at only
/// 50% on a Portuguese IRS return. UK (post-Brexit), Switzerland and Norway are European but NOT EU
/// members — no exclusion, so they are deliberately absent.
///
/// CAVEAT this set cannot fix: `market` is the LISTING VENUE, not the payer's tax residence, and it
/// errs BOTH ways. An Irish-domiciled S&P 500 name (ACN, ETN, MDT…) or a Dutch NV's New York line
/// (ASML) carries no suffix and reads "USA" here, so it is under-credited. A Xetra twin of a US
/// company (APC.DE, NVD.DE, LAR0.DE, MTE.DE, AP2.DE…) reads "Germany", so a US payer is OVER-credited:
/// keep 0.76 where 0.72 applies. (#1525) sizes both: `dividend_weight` 0.5 x yield (in %) x 0.04 =
/// 0.02 x yield points before the damps, at most 0.12 at the 6 % cap, and on the 2026-11-14 book no
/// seat moved. (#1526)'s `fetch::sec_incorporation` now reads a stock's state of incorporation, but
/// only for the page's display-only US estate row; nothing here reads it.
const EU_MARKETS: [&str; 12] = [
    "Germany", "France", "Netherlands", "Italy", "Spain", "Austria",
    "Portugal", "Belgium", "Finland", "Sweden", "Denmark", "Ireland",
];

/// Is this `Quote.market` an EU member state (see `EU_MARKETS`)?
pub fn is_eu_market(market: &str) -> bool {
    EU_MARKETS.contains(&market)
}

/// (S-8Y) the four price stats whose window is LONGER than 8 years, re-measured on just the last 8.
/// The `S-8Y` column pins the long-CAGR window to 8 years, but every other price stat on a `Quote` is
/// computed once at fetch time over the whole ~10y daily payload — so without these the column mixed
/// an 8-year CAGR with 10-year range/R²/drawdown and only half meant what its header said.
/// Deliberately NOT the whole set: `above_ma_pct` (200wk ≈ 3.8y) and `volatility_pct` (~1y) already
/// sit inside 8 years and cannot move, so re-slicing them would be dead code.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Stats8 {
    pub range_pct: f64,
    pub trend_r2: f64,
    pub max_drawdown_pct: f64,
    pub underwater_yrs: Option<f64>,
}

/// (#469) Company facts for the page only: the NAME link and the SHORT%/TARGET% cells. DISPLAY-ONLY,
/// filled by `fetch::enrich_profile` (stocks) and `fetch::enrich_etf_cells` (funds' `site`, (#479) USE/REPL, (#621) TER/AUM), never scored.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Profile {
    pub site: Option<String>,      // https home page: Nasdaq's CompanyUrl for a stock, the justETF profile for a fund
    pub short_shares: Option<f64>, // FINRA's newest settlement-date short position, in shares
    pub target_pct: Option<f64>,   // Nasdaq's 1-year consensus price target vs the previous close, %
    pub analysts: Option<u32>,     // buy + hold + sell opinions behind that target
    #[serde(default)]
    pub use_class: Option<String>, // (#479) justETF's distribution policy as BF's token, read by the USE cell only when BF has none
    #[serde(default)]
    pub repl: Option<String>,      // (#479) justETF's replication as BF's token, read by the REPL cell only when BF has none
    #[serde(default)]
    pub sector: Option<String>,    // (#481) Nasdaq's sector, read by the SECTOR cell only when the universe CSV has none
    #[serde(default)]
    pub index: Option<String>,     // (#490) justETF's index name, read by the INDEX cell only when BF has no benchmark
    #[serde(default)]
    pub cik: Option<String>,       // (#540) the SEC CIK, 10 digits, for the REPORTS link; None = not an SEC filer
    #[serde(default)]
    pub about: Option<String>,     // (#542) Nasdaq's company description, cut to ~2 sentences, for the REPORTS hover
    #[serde(default)]
    pub ter: Option<f64>,          // (#621) justETF's TER in %, read by the TER cells only when neither BF nor Yahoo has one; never by a gate or the score
    #[serde(default)]
    pub aum: Option<f64>,          // (#621) justETF's fund size in EUR, read by the AUM cells only when neither BF nor Yahoo has one; never by a gate or the score
    #[serde(default)]
    pub beta: Option<f64>,         // (#1199) `core::beta` of `trail_monthly` on the S&P 500's, stamped by `screen` like `cik`; the BETA cell only, never a gate or the score
}

// (#473) serde's skip test for a count: universe.json carries `super_buyers` on the flagged names alone.
fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// (#1484) What `core::bar_check` read: monthly bars checked against the daily chart, how many were off by over 2 %,
/// the largest gap (monthly over daily, %) and the month it sat in.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BarCheck {
    pub checked: usize,
    pub off: usize,
    pub worst: f64,
    pub worst_at: Option<NaiveDate>,
}

/// (#1484) The walk's view of one live name, filled by `fetch::quote_one` under `print_parity` only: `walk` is
/// [`backtest_quote`] on the long monthly chart the walk itself reads (the walk's anchor map), `merged` the same
/// function on the page's own merged series (the page's bars on the walk's anchor map), `bars` the monthly bars
/// against the daily chart.
#[derive(Debug, Clone)]
pub struct Parity {
    pub walk: Quote,
    pub merged: Quote,
    pub bars: BarCheck,
}

// (#391) serde: the page engine re-ranks the published pool (`web::Universe`) in the browser.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Quote {
    pub ticker: String,
    pub price: String,   // "€123.45", "123.45 USD?" (FX unknown), "err", "no data"
    pub dip: String,     // "-3.2%"
    pub drop_pct: f64,   // numeric, for alert threshold
    pub market: String,
    pub instrument_type: String, // Yahoo chart-meta instrumentType ("ETF"/"EQUITY"/"CRYPTOCURRENCY"/...); the reliable asset-class signal, vs the name-substring guess. "" if absent.
    pub head: String,        // first headline ("" if none)
    pub news_block: String,  // up to 3 headlines, "- ..\n- .." (alert body)
    pub perf: Vec<Option<(String, f64)>>, // aligned to HORIZONS: (past_eur_str, pct) or None
    // (#88) the SAME legs, never deflated — the units every backtest receipt was fitted in. EMPTY is
    // the signal, exactly as `capped_cagr`'s absence is (`picks::life_leg_cagr`): the live fetch fills
    // this only when `inflation_adjust.score_on_nominal` is on, and `backtest_quote` never fills it, so
    // `picks::perf_pct` falls through to `perf` and the shipped lane stays byte-identical. Filled, it is
    // what every gate, score term AND printed % column reads (`col_cell` goes through `perf_pct` too).
    pub perf_nominal: Vec<Option<(String, f64)>>,
    // (#400) true = the >=1Y % legs `perf_pct` prints are deflated: a series was in hand and
    // `score_on_nominal` was off. One run-wide fact stamped per quote so it rides universe.json into the
    // page engine, whose `perf_pct` prints CI's legs whatever an uploaded config says. The page's
    // glossary names the unit from it. `default` = nominal, which is what a stub, a backtest and an
    // older snapshot all print.
    #[serde(default)]
    pub legs_real: bool,
    // (#436) Berkshire Hathaway's 13F BOUGHT this name (new, or more than 1.05x the shares) in one of
    // the last four quarter-to-quarter transitions. DISPLAY ONLY: the `w` rank flag and the track `brk`
    // shadow read it, no score term or gate ever does. Stamped by `fetch::stamp_brk` on equities only;
    // false in every stub and backtest. Serialized only when set, so universe.json grows by the flagged
    // names alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub brk_bought: bool,
    // (#442) Berkshire's NEWEST 13F holds this name, whenever it was bought. The `W` rank flag and the
    // track `brkh` shadow read it, and since (#472) `growth_brk_held_boost` multiplies its score.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub brk_held: bool,
    // (#444) The Social Arbitrage trading table names this company: a superinvestor buy, a recent
    // social-arbitrage video or the hand list. Same contract as `brk_bought`: the `s` rank flag and the
    // track `soc` shadow read it, nothing scores it. Stamped by `fetch::stamp_social` on equities only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub social: bool,
    // (#472) the superinvestor half of `social` alone: how many of Dataroma's superinvestors bought it last
    // quarter (8+ to list), or the SEC 13F fallback's managers; 0 = none. (#473) The score takes
    // `growth_superinvestor_boost` once per `growth_superinvestor_step` buyers.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub super_buyers: u32,
    // (#473) the other half: a recent social-arbitrage video or the hand list names it. The score takes
    // `growth_social_boost`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub social_tip: bool,
    pub name: String,    // human-readable instrument name (falls back to ticker)
    pub trend: String,   // "↑ 2w" / "↓ 5d": current direction + how long it has held
    pub mom_pct: Option<f64>, // % change vs ~1 month ago (None if no data); <0 = falling
    pub div_eur: Vec<Option<f64>>, // total dividends/share (EUR) per DIV_HORIZONS; None = short history
    pub price_eur: Option<f64>, // current close in EUR (None if FX unknown); for dividend yield
    pub close_native: Option<f64>, // (Item 19) latest close in the listing's OWN currency (NOT FX-converted) — paired with native EPS for a currency-consistent earnings_yield, same number the backtest scores on
    pub quote_currency: Option<String>, // (FX) which currency `close_native` IS, straight from Yahoo ("USD", "EUR", "GBp" for pence-quoted LSE). Needed because a foreign filer's statements are in ITS currency, not the listing's — ASML reports EUR and trades USD — so pairing EPS with a price requires proving both sides match FIRST. None = unknown -> callers must not convert
    pub last_close_date: Option<NaiveDate>, // (D) date of the most recent close bar — stale (old) = a halted/dead listing frozen at an old price; LIVE-only, None in stub/backtest (staleness is a live-fetch data-quality gate)
    pub drawdown_pct: f64, // % below the high of the last ~high_days (picks "on sale" signal)
    pub intraday: [Option<f64>; 3], // % change over [1h, 6h, 12h] = 1/6/12 hourly bars back; None if too few bars
    pub avg_turnover_eur: Option<f64>, // avg daily turnover (close*volume, EUR) ~last 30 sessions; liquidity proxy
    pub volatility_pct: Option<f64>,   // daily-return stdev (%) ~last year; the asset's "normal swing" for the picks score
    // (P4) MAX: the largest single-day gain in the trailing month, %. A DIFFERENT question from the two
    // price-shape terms already here — `volatility_pct` averages the whole distribution and `above_ma_pct`
    // measures a level stretch, and a name can sit calm and near its mean on both while having printed one
    // +38% day last week. That lottery-ticket day is the documented signal, and nothing in the tree sees it.
    pub max_daily_1m: Option<f64>,
    /// (#1136) The bubble damp's volatility flag: the stdev of the last year's bar returns over that of the
    /// year before ([`vol_change`]). Not serialized, so the page payload is unchanged and the in-browser
    /// engine reads None, which leaves the flag off there.
    #[serde(skip)]
    pub vol_change: Option<f64>,
    pub below_ma_pct: f64,             // % below the ~200-week SMA (structural "cheap vs long trend"); 0 if at/above or history too short
    pub ma200d_pct: Option<f64>,       // (#505) signed % vs the 200-SESSION SMA, only for a name listed under the 200 weeks above_ma_pct needs. DISPLAY ONLY, the ABV-MA cell's ᵈ
    pub above_ma_pct: f64,             // % ABOVE the ~200-week SMA (overextension "how far it ran"); 0 if at/below or history too short. Growth-lane brake on blow-off tops
    pub pe_ratio: Option<f64>,         // trailing P/E for the valuation tilt; None for crypto/ETF/no-earnings/no source (-> neutral)
    pub mvrv: Option<f64>,             // (#45) CRYPTO ONLY — market cap / realized cap (CoinMetrics `CapMVRVCur`). The coin's price against what its holders actually paid; <1 = the market sits below its own aggregate cost basis. This is the per-coin form of the Bitcoin-only NUPL already fetched (NUPL = 1 - 1/MVRV), and what `crypto_max_mvrv` gates on. None for every non-coin, and for most coins — CoinMetrics serves ~17 of the top 100. BACKTEST-BLIND in practice: `backtest_quote` never fills it, and no crypto row is growth-scored at any cutoff anyway
    pub roe: Option<f64>,              // (F) trailing return-on-equity (%) — the core profitability/QUALITY factor; None for crypto/ETF/no-earnings/no source (-> neutral). BACKTEST-BLIND (point-in-time, can't reconstruct as-of)
    pub expense_ratio: Option<f64>,    // (TER) ETF annual expense ratio (%); None for stocks/crypto/no source. DISPLAY-ONLY (`ter` column) — the one cost that compounds against a decades hold
    pub range_pct: f64,                // percentile rank (0..100) of the last close in its own ~10y history; 100=at high. picks discount = 100-this
    pub trend_r2: f64,                 // (A) R² (0..1) of the log-price trend — how steadily it compounds; damps CAGR endpoint-luck. 0 = no/short history
    pub trend_cagr: Option<f64>,       // (#14) annualized CAGR from the log-price trend SLOPE (endpoint-robust); precomputed at build, ranked on only when `use_trend_cagr`. None = <2 points
    pub max_drawdown_pct: f64,         // (C) worst peak-to-trough decline (%) in its history; feeds the Calmar (return-per-pain) reward. 0 = never down/no history
    pub downside_dev_pct: Option<f64>, // (r39) per-bar downside deviation — `volatility_pct` counting only DOWN moves. BACKTEST-PROBE-ONLY (Sortino candidate); no score path and no live fill read it, so it is None everywhere except `backtest_quote`
    pub roll5y_pos_pct: Option<f64>,   // (consistency) % of rolling ~5y windows with a positive NOMINAL return, from the same closes. DISPLAY-ONLY footer ("how often did 5 patient years pay?"); None = <5y of history — never a fake 100%
    pub underwater_yrs: Option<f64>,   // (underwater) longest stretch below the prior peak, in years (~252 sessions/yr, 365 bars for a coin), ongoing stretch counts. DISPLAY-ONLY footer — MAXDD's missing twin: depth says how far down, this says how LONG the pain lasted. None = <2 usable closes
    pub worst_5y_pct: Option<f64>,     // (worst-5y) single worst rolling ~5y NOMINAL outcome (%), severity twin of roll5y_pos_pct's frequency. DISPLAY-ONLY footer; None = <5y of history — no claim
    pub roll10y_pos_pct: Option<f64>,  // (10y-consistency, r16) same walk at the DECADE horizon the book is actually held for. DISPLAY-ONLY footer; None = <10y of history — never a fake 100%
    pub worst_10y_pct: Option<f64>,    // (worst-10y, r16) single worst rolling ~10y NOMINAL outcome (%), severity twin at the decade horizon. DISPLAY-ONLY footer; None = <10y of history — no claim
    pub year_returns: Vec<(i32, f64)>, // (r11) each COMPLETE calendar year's % return from the fetched daily window, ascending. DISPLAY-ONLY footer (regime check: losing whole years); empty = <2 usable years — no claim. NOT filled in backtest_quote (display-era, edge-blind by construction — unlike `life_cagr`, which (#3j) fills there)
    pub fund_factor: Option<f64>,      // (G) the ONE as-of fundamental factor folded into growth_score (e.g. revenue accel). Set in the backtest (from fund_factors) so the term is ablatable, and live only on the small/check-scale path; None -> neutral (universe screen & price-only backtest)
    // (G+) the WHOLE as-of fundamental struct, so `growth_fund_extra` can weigh several named terms
    // without a carrier field per factor. Set at the same three sites that fill `fund_factor`.
    // `fund_factor` stays because the factor SWEEP injects a value there directly, per candidate
    // factor, without rebuilding FundFactors — that machinery keeps working untouched.
    pub fund: Option<FundFactors>,
    pub age_years: Option<f64>,        // listing age in years from the FULL (monthly-backfilled) history; the `yrs` column, the `growth_min_age_years` gate and (#1136) the bubble damp's `young` flag. Filled in the backtest too, over the `[..=as_of]` slice. None = no data / stub
    pub life_cagr: Option<f64>,        // whole-life endpoint CAGR (%) over that full history, via `core::life_cagr`. NOT display-only since (#3i)/(#3j): the `cagr` column, the `growth_min_cagr` whole-life bar, and the growth RANK when `use_life_cagr` is on. Filled in the backtest too (same fn, `[..=as_of]` slice) -> train==serve. None = <6mo history / non-positive first close / stub
    pub young_ret_pct: Option<f64>,    // (#507) plain % since the first close for a name listed under the 6 months `life_cagr` needs, any age down to one bar (0%). DISPLAY ONLY, the CAGR cell's ⁱ
    pub capped_cagr: Option<f64>,      // (#3l/#73) endpoint CAGR over the last min(age, life_cagr_max_years) years, via `core::capped_life_cagr`. ONE reader: `picks::life_leg_cagr`, i.e. `growth_min_cagr`'s whole-life reject bar — (#73) repointed this field from the RANK (where (#3l) measured it at -66 edge and shipped it off) to that bar. Filled at the same two sites as `life_cagr` (fetch + backtest_quote), same knob read via the free accessor -> train==serve. None = knob off / <5y of history, and the bar then falls back to the uncapped `life_cagr` it always used -> the pool is unchanged at 0 and young names never move
    pub life_return_pct: Option<f64>,  // whole-life CUMULATIVE real return (%) over that same full history, via `core::life_return`. DISPLAY-ONLY, and deliberately NOT an entry in `perf`: `picks::perf_fill` prints it (marked `≈`) in a long rung the record ALMOST reaches, and putting it in `perf` would hand it to `perf_pct` and therefore to every gate. None = <6mo history / non-positive first close / stub / BACKTEST (never rendered there)
    pub trail_monthly: Vec<f64>,       // (#41) up to 36 trailing MONTH-over-MONTH returns (%), newest last, via `core::monthly_returns_tail`. Sole input to the growth_corr_cap redundancy skip. Built from the DAILY chart live and from the monthly slice in the backtest — the same fn, so a pair's correlation means the same thing in train and serve. Empty = no history / stub -> unjudgeable, and an unjudgeable pair never blocks
    pub tr_cagr: Option<f64>,          // (TR-CAGR) life_cagr + the whole-life dividend sum added to the endpoint — LOWER-BOUND total return (payouts added, not reinvested). ≈ life_cagr for Acc funds/non-payers. (#99) its gate uplift was retired (#817); read by the `trcagr` column. Filled at BOTH sites since (#99) — fetch and `backtest_quote`, the same `core::tr_life_cagr` over the same `[..=as_of]` slice and the same as-of dividends `div_eur` reads -> train==serve. (#572)'s `tr_life` score term was retired (#818)
    pub history_proxied: bool,         // (history_proxy) closes bridged from a configured older same-strategy twin — CAGR/YRS describe the STRATEGY, not this listing; rendered as `~` so the bridge is never invisible
    pub stats_8y: Option<Stats8>,      // (S-8Y) the >8y price stats re-measured on the last 8 years, for the 8Y-pinned diagnostic column ONLY — never read by the live score. None = no history older than 8y (its whole record IS the window, so the full-window stats already are the 8y ones) / stub / backtest
    // (#326) THE MARKET'S OWN STATE at this quote's as-of date — the only two fields on `Quote` that
    // describe something other than this name. They exist so the regime valve (`picks::regime_floor`)
    // can cap a procyclical floor with the index's counterpart WITHOUT giving the gate stack a date or
    // a pool argument: `score_parts` stays pure `(&Quote, &BuyHeuristic)` and every caller (gate sweep,
    // NOTCH BOOK/TAIL, lane, sim) prices the valve unchanged. Filled at the two sites that build real
    // quotes — `backtest::stamp_regime` per cutoff and `screen::run` once from the ^GSPC quote. None
    // anywhere else (stub, `check`, price-only probes) and None means INERT: the shipped floor stands.
    pub bench_1y_pct: Option<f64>,     // the index's trailing 1Y return (%) at this date; caps `growth_min_1y_pct`
    pub bench_range_pct: Option<f64>,  // the index's own `range_pct` over the SAME ~10y window names use; caps `growth_min_range_pct`
    /// (#1393) `measure_endpoint(closes) / closes.last()` — the smoothed-over-raw endpoint ratio of the
    /// series this quote was built from, filled by BOTH quote builders (`fetch::quote_one` on the daily
    /// chart, `backtest_quote` on the cutoff slice). `picks::net_return` divides it out of a momentum key
    /// under `momentum_one_endpoint`, so the 12-7 and 12-1 keys read `p_short/p_long - 1` instead of
    /// carrying the mixed-endpoint tilt. None (stub, dumps and journal rows before the field) = 1.0 = today's key.
    #[serde(default)]
    pub endpoint_ratio: Option<f64>,
    /// (#1484) the walk's view of this name, `print_parity` only; never serialized, so no journal or page payload moves
    #[serde(skip)]
    pub parity: Option<Box<Parity>>,
    /// (#328) The CAGR floor THIS quote's GICS sector earned from the sector door, or None when the
    /// door found no cohort for it. DERIVED per run and STAMPED by the caller, never fetched and never
    /// configured: `screen` stamps it from the current pool, `backtest` from the cutoff BEFORE this one
    /// (point-in-time — a cutoff must never help set the bar it is judged against).
    ///
    /// Stamped whether or not the knob is armed, and read only when `growth_sector_leaders > 0`. That
    /// split is deliberate: it lets the SECTOR BOOK row price the door at every run for free by simply
    /// re-scoring with the knob flipped, while a knob-off run stays byte-identical.
    ///
    /// It lives on the Quote rather than on `BuyHeuristic` because `min_cagr_floor` is per-quote and
    /// ~20 `growth_score` call sites share one `&BuyHeuristic` — threading a per-cutoff map through all
    /// of them is the wide edit that reds the mutation gate. `Quote` carries no serde, so this field
    /// shifts no golden, no cache and no journaled fingerprint.
    pub growth_sector_floor: Option<f64>,
    /// (#569) `picks::name_class` stamped once, as (is ETF, name refusal), by the backtest's
    /// `stamp_asset_class` after it sets the name and type. None = derive live (every other quote). Soft
    /// scoring re-reads these ~15 times per failing stock, and each read lowercased and scanned the name:
    /// ~60% of a fund backtest's wall time. Not serialized, so the page payload is unchanged.
    #[serde(skip)]
    pub name_class: Option<(bool, Option<&'static str>)>,
    pub sector: Option<String>,        // (#44) GICS sector, joined from the constituents CSVs (`fetch::sector_map`) — the sole input to the commodity flag/damp for stocks. Set on BOTH `screen` paths (the universe fetch and, since the explain mismatch, the explicit-args one). None for ETFs/crypto (funds carry no GICS; their path is name tokens), for `check` (its growth table is explicitly "derived from the table above — no extra fetch", a contract worth more than the flag), and for `check`. CORRECTED (#95): the claim that this is None "in the BACKTEST pool -> `is_commodity` false there -> damp ×1.0 -> validated edge untouched" is FALSE and has been since `stamp_asset_class` started stamping it — the same class of stale claim the `sharpe_cap_etf` receipt corrected on 2026-08-02. The damp IS live in the walk, on TODAY's label at every cutoff; `backtest_drop_lookahead_sector` is the knob that makes the old sentence true again
    pub aum_eur: Option<f64>,          // (AUM) fund size from the Börse Frankfurt universe payload, EUR-approximate (BF mixes fund currencies; ±FX is immaterial vs the order-of-magnitude gate). ETFs/ETPs only; None = not a fund / not in BF / backtest -> gate inert
    pub ter_fallback: Option<f64>,     // Yahoo quoteSummary TER (%) for funds with NO BF facts (venue/regulatory-only rows). Read ONLY via ter_shown() for display + H/CORE — kept out of expense_ratio because ter_damp SCORES that field (a merged run moved live ranks; scoring lane closed)
    pub aum_fallback: Option<f64>,     // Yahoo quoteSummary totalAssets for the same funds, quote-currency ≈ EUR. Read ONLY via aum_shown() for display + H/CORE — the closure-risk AUM gate stays on BF aum_eur
    #[serde(deserialize_with = "leak_str")]
    pub use_of_profits: Interned, // (USE) share class from the same BF row: "Acc"/"Dist". DISPLAY-ONLY — never scored: the price-only CAGR already prices the Dist payout drag (payouts leave the NAV), so Acc twins win by construction
    #[serde(deserialize_with = "leak_str")]
    pub replication: Interned,    // (REPL) replication method, same BF row: "Swap"/"Full"/"Opt"/"Hybr"/"Samp". DISPLAY-ONLY counterparty-structure legibility (swap-based US-index funds also legally dodge dividend withholding — why they track so well)
    pub benchmark: Option<String>,     // BF benchmark-index name, lowercased at capture (BF normalizes it: same-index funds share the literal string, hedged classes differ). Used ONLY for history_proxy twin HINTS — never scored, never a match key beyond exact `==`
    pub domicile: Option<String>,      // (DOM) fund legal domicile from the ISIN prefix ("IE"/"LU"/"DE"…). DISPLAY + CORE-shortlist ordering (IE first: 15% US-dividend withholding treaty vs LU's 30% ≈ +0.2%/yr on a US/world fund) — never scored; None for stocks/crypto, watchlist-only runs and backtest
    pub rev_yoy: Option<f64>,          // newest COMPLETE-fiscal-year revenue growth (%) vs the prior FY, from the same income-statement pipeline `report` prints. DISPLAY-ONLY (stocks) — the fund-factor family measured null for ranking; enriched only for the displayed top rows, None otherwise/backtest
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rev_ytd: bool,                 // (#504) rev_yoy is year-to-date vs the same months a year earlier: a filer with only 10-Qs (HONA, CBRS). DISPLAY-ONLY, the REV-YoY cell's ‡
    pub eps_yoy: Option<f64>,          // newest complete-FY EPS growth (%) vs the prior FY. DISPLAY-ONLY, same scoping as rev_yoy
    pub net_margin_fy: Option<f64>,    // newest complete-FY net margin (%). DISPLAY-ONLY, same scoping as rev_yoy
    pub buyback_yoy: Option<f64>,      // newest complete-FY net share-count change, sign-flipped (+ = buying back, − = diluting). DISPLAY-ONLY (stocks), same scoping as rev_yoy
    pub shares_out: Option<f64>,       // (#395) units outstanding, for the MCAP cell (× price_eur): a stock's newest complete-FY diluted weighted-average share count (same rollup and scoping as rev_yoy), a coin's CoinGecko circulating supply. DISPLAY-ONLY; None for funds, which show AUM instead
    pub insider_90d: Option<(u32, u32)>, // (#448) open-market insider (buys, sales) dated in the 90 days to today, from SEC Form 4s. DISPLAY-ONLY: `fetch::enrich_insider` fills the printed and (#1209) shadow-table stock rows only; None = no SEC coverage or a run that hit the fetch budget
    pub top10: Option<f64>, // (#465) % of the fund held in its 10 biggest holdings (Yahoo topHoldings). DISPLAY-ONLY: `fetch::enrich_etf_cells` fills the printed ETF + CORE funds and their other listings
    #[serde(default)]
    pub td_years: Vec<f64>, // (#465) yearly tracking difference %, oldest year first (trackingdifferences.com). DISPLAY-ONLY, same rows as top10
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_holdings: Vec<String>, // (#510) the fund's Yahoo top-10 holding symbols, same rows as top10. SCORED only through `growth_etf_one_per_overlap`'s trim
    pub look_fair: Option<f64>, // (#521) an ETF's FAIR ÷ price, its top-10 holdings' own stock FAIR weight-averaged (`picks::look_through_fair`). DISPLAY-ONLY: `fetch::enrich_etf_cells` fills the same rows as top10
    pub ep_fair: Option<(f64, String)>, // (#519) a non-US stock's FAIR ÷ price + span marker from Eulerpool's annual FCF (`picks::ep_fair_ratio`), where SEC filed no FCF. DISPLAY-ONLY: never `fund`, which is scored; `fetch::enrich_eulerpool_fcf` fills pooled stock rows
    pub ep_fund: Option<FundFactors>, // (#707) `fund_factors` over Eulerpool's annual statements, for a stock with no SEC fiscal-year row (non-US, or US before its first 10-K). DISPLAY-ONLY: the cells read it before `fund`, which stays the scored one; `fetch::enrich_eulerpool_fcf` fills pooled stock rows
    pub next_earnings: Option<NaiveDate>, // (#449) next scheduled earnings report, from Nasdaq's earnings calendar since (#450). DISPLAY-ONLY: `fetch::enrich_earnings` fills the printed and (#1209) shadow-table stock rows only
    #[serde(default)]
    pub profile: Profile, // (#469) DISPLAY-ONLY: the NAME link + SHORT%/TARGET% facts, printed and shadow-table rows only
    pub annual_brief: Option<String>,  // (B) one-line multi-year trajectory (rev chain + margin move + EPS CAGR + source) from the SAME rollup the snapshot above uses — screen's fundamentals footer. DISPLAY-ONLY, same scoping as rev_yoy
    pub splits: Vec<(NaiveDate, f64)>, // (#82) (effective date, ratio) from the chart's events.splits; a 4:1 split is 4.0, ascending. NOT SCORED and never will be — it exists so `track` and `sim`, which replay prices journaled BEFORE a split against a series retro-adjusted AFTER one, can restate the old price into today's share definition. Empty for stubs and for `backtest_quote`, which walks one internally consistent series and has nothing to restate
    // (#1245) the backtest walk's event flags, one bit each: 1 a dividend cut, 2 a reverse split, 4 a fresh S&P
    // add, all inside `growth_event_months` before the cutoff (`backtest::event_flags`). Each set bit docks a
    // stock one more `growth_gate_soft` step in `picks::score_parts`. Only the walk stamps it, with the knob on.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub event_flags: u32,
    // (#1247) a close-to-close move above 4x or under 1/4 between the cutoff and the end of its forward
    // window (`backtest::jump_ahead`). Only the walk stamps it, under `jumps`, and only
    // `report_jump_census` reads it: no score term or gate does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub jump_ahead: bool,
    // (#1277) the last ten years of the price series: the log-trend R² and the longest stretch below a
    // past high, in years. One window on both paths and at any bar size ([`last_decade`]), unlike
    // `trend_r2` (the whole backtest slice, ~10y live) and `underwater_yrs` (daily runs only). None =
    // under five years of bars. No score reads them: (#1280) deleted the two gates the grid refused, and
    // the fields stay filled so a later census can read them without a refetch.
    #[serde(default)]
    pub trend_r2_10y: Option<f64>,
    #[serde(default)]
    pub underwater_yrs_10y: Option<f64>,
    // (#1277) the largest `fund.mcap` in its sector at the same cutoff (`backtest::stamp_top_dogs`). Only the
    // walk stamps it, so it is None live, and None with no sector or no mcap. No score reads it since
    // (#1280) deleted the gate the grid refused.
    #[serde(default)]
    pub sector_top_dog: Option<bool>,
    // (#1304) two crowd marks only the walk measures, so both are None live: the share of rolling 3-year
    // windows over the last decade in which the name beat the index (`backtest::rel_win_share`, None under
    // six windows), and the months in a row the name passed the hard buy rules (`backtest::stamp_admit_tenure`).
    // `picks::consensus_marks` reads them; no score does.
    #[serde(default)]
    pub rel_win_share_10y: Option<f64>,
    #[serde(default)]
    pub admit_tenure_months: Option<u32>,
}

/// (#391) `use_of_profits`/`replication`. An alias because serde's derive reads a literal `&'static str`
/// field as a borrow of the input and would then demand input that lives forever.
pub type Interned = Option<&'static str>;

/// (#391) Reads `use_of_profits`/`replication` back as the `&'static str` the fetch side interns.
/// shortcut: leaks one short string per quote read. The only reader is the page engine, which reads
/// one pool per instance; intern against a fixed list if a long-lived process ever reads these.
fn leak_str<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<&'static str>, D::Error> {
    Ok(<Option<String> as serde::Deserialize>::deserialize(d)?.map(|s| &*Box::leak(s.into_boxed_str())))
}

impl Quote {
    /// A bare row for error/no-data cases (mirrors Python's "err"/"no data" Quote).
    pub fn stub(ticker: &str, price: &str, head: &str, name: &str) -> Quote {
        Quote {
            growth_sector_floor: None, // (#328) stamped per run by the caller, never fetched
            name_class: None,
            ticker: ticker.to_string(),
            price: price.to_string(),
            dip: String::new(),
            drop_pct: 0.0,
            market: market_of(ticker),
            instrument_type: String::new(),
            head: head.to_string(),
            news_block: String::new(),
            perf: Vec::new(),
            perf_nominal: Vec::new(), // (#88) empty = "score on `perf`", the default and the backtest's only state
            legs_real: false,         // (#400) nothing deflated a stub's legs
            brk_bought: false,
            brk_held: false,
            social: false,
            super_buyers: 0,
            social_tip: false,
            name: name.to_string(),
            trend: String::new(),
            mom_pct: None,
            div_eur: Vec::new(),
            price_eur: None,
            close_native: None,
            quote_currency: None,
            last_close_date: None,
            drawdown_pct: 0.0,
            intraday: [None; 3],
            avg_turnover_eur: None,
            volatility_pct: None,
            max_daily_1m: None,
            vol_change: None,
            below_ma_pct: 0.0,
            ma200d_pct: None,
            above_ma_pct: 0.0,
            pe_ratio: None,
            mvrv: None,
            roe: None,
            expense_ratio: None,
            range_pct: 0.0,
            trend_r2: 0.0,
            trend_cagr: None,
            max_drawdown_pct: 0.0,
            downside_dev_pct: None,
            roll5y_pos_pct: None,
            underwater_yrs: None,
            worst_5y_pct: None,
            roll10y_pos_pct: None,
            worst_10y_pct: None,
            year_returns: Vec::new(),
            fund_factor: None,
            fund: None,
            age_years: None,
            life_cagr: None,
            young_ret_pct: None,
            capped_cagr: None,
            life_return_pct: None,
            trail_monthly: Vec::new(),
            tr_cagr: None,
            history_proxied: false,
            stats_8y: None,
            bench_1y_pct: None,    // (#326) no market context on a stub -> the regime valve is inert
            bench_range_pct: None, // (#326) ditto
            endpoint_ratio: None, // (#1393) no series on a stub -> the momentum keys read as before
            parity: None,
            sector: None, // (#44) stamped in `screen` from the universe CSV; stubs/backtest stay None
            aum_eur: None,
            ter_fallback: None,
            aum_fallback: None,
            use_of_profits: None,
            replication: None,
            benchmark: None,
            domicile: None,
            rev_yoy: None,
            rev_ytd: false,
            eps_yoy: None,
            net_margin_fy: None,
            annual_brief: None,
            buyback_yoy: None,
            shares_out: None,
            insider_90d: None,
            next_earnings: None,
            profile: Profile::default(),
            top10: None,
            td_years: Vec::new(),
            top_holdings: Vec::new(),
            look_fair: None,
            ep_fair: None,
            ep_fund: None,
            splits: Vec::new(),
            event_flags: 0,
            jump_ahead: false,
            trend_r2_10y: None,
            underwater_yrs_10y: None,
            sector_top_dog: None,
            rel_win_share_10y: None,
            admit_tenure_months: None,
        }
    }

    /// (#1047) The fetch stored the `err` or `no data` stub in place of a price.
    pub fn is_failed(&self) -> bool {
        self.price == "err" || self.price == "no data"
    }

    /// TER as SHOWN: BF first, Yahoo fallback second. For display cells + the H/CORE flag only —
    /// never feed this into scoring/gates (they stay on the raw BF `expense_ratio` so momentum ranks
    /// are byte-identical with pre-fallback runs).
    pub fn ter_shown(&self) -> Option<f64> {
        self.expense_ratio.or(self.ter_fallback)
    }

    /// AUM as SHOWN: BF first, Yahoo fallback second. Same display/H-CORE-only stance as `ter_shown`.
    pub fn aum_shown(&self) -> Option<f64> {
        self.aum_eur.or(self.aum_fallback)
    }
}

/// Compound annual growth rate (%) implied by a cumulative % over `years`: +285% over 10y ≈
/// 14.4%/yr. Annualizing makes returns over different spans comparable (a 5y vs a 10y vs a 20y
/// leg). Clamps the growth factor just above 0 so a near-total loss can't NaN the fractional root.
pub fn cagr(cumulative_pct: f64, years: f64) -> f64 {
    if years <= 0.0 {
        return cumulative_pct;
    }
    let factor = (1.0 + cumulative_pct / 100.0).max(1e-9);
    (factor.powf(1.0 / years) - 1.0) * 100.0
}

/// (#41) Up to `k` trailing MONTH-over-MONTH returns (%), oldest first, newest last.
///
/// ONE definition for BOTH callers, for the same reason `life_cagr` is: the live fetch hands this a
/// DAILY chart and the backtest hands it an already-MONTHLY slice, and a correlation is only meaningful
/// if both sides resampled identically. Taking the LAST close in each calendar month makes the monthly
/// case a no-op (one close per month is already its own last), so the two paths agree by construction
/// rather than by two functions happening to match.
///
/// Non-positive closes are dropped before pairing — a zero close would make the ratio explode, and the
/// resulting month gap is harmless to a correlation that already demands 12 overlapping points.
pub fn monthly_returns_tail(dates: &[NaiveDate], closes: &[f64], k: usize) -> Vec<f64> {
    let mut month_end: Vec<f64> = Vec::new();
    let mut cur: Option<(i32, u32)> = None;
    for (i, d) in dates.iter().enumerate() {
        let c = match closes.get(i) {
            Some(&c) if c > 0.0 => c,
            _ => continue,
        };
        let key = (d.year(), d.month());
        if cur == Some(key) {
            *month_end.last_mut().expect("cur is Some only after a push") = c; // later close in the same month wins
        } else {
            month_end.push(c);
            cur = Some(key);
        }
    }
    let rets: Vec<f64> = month_end.windows(2).map(|w| (w[1] / w[0] - 1.0) * 100.0).collect();
    rets[rets.len().saturating_sub(k)..].to_vec()
}

/// (#41) Correlation of two trailing monthly-return windows, ALIGNED on their most recent months and
/// requiring 12 of overlap — the evidence bar every gate here uses. Distinct from `pearson`, which
/// demands equal lengths and only 2 points: two names with different listing ages never have equal-length
/// trails, and 2 months of overlap is not a verdict. The math itself is `pearson`'s, on the aligned tails.
pub fn corr_tail(a: &[f64], b: &[f64]) -> Option<f64> {
    let k = a.len().min(b.len());
    if k < 12 {
        return None;
    }
    pearson(&a[a.len() - k..], &b[b.len() - k..])
}

/// (#1199) The BETA cell: how far a name's monthly return moves per 1% of the index's, cov ÷ var over
/// the trailing months both tails share, aligned on their newest month like [`corr_tail`]. None under
/// 24 shared months or on a flat index. Display only: no gate or score reads it.
/// shortcut: aligns on each tail's newest month, so a name whose last close is a month stale pairs each
/// month with the index's next one; dated tails would fix it.
pub fn beta(a: &[f64], m: &[f64]) -> Option<f64> {
    let k = a.len().min(m.len());
    if k < 24 {
        return None;
    }
    let (a, m) = (&a[a.len() - k..], &m[m.len() - k..]);
    let mm = m.iter().sum::<f64>() / k as f64; // the name's own mean drops out: the index's deviations sum to 0
    let var: f64 = m.iter().map(|y| (y - mm) * (y - mm)).sum();
    (var > 0.0).then(|| a.iter().zip(m).map(|(x, y)| x * (y - mm)).sum::<f64>() / var)
}

/// (#41) Greedy redundancy skip: walk `trails` in RANKED order and keep an entry only if its
/// correlation with every already-kept entry stays under `cap`. Returns the kept INDICES so the caller
/// keeps its own row type. Unjudgeable pairs (empty trail, <12mo overlap) never block — a brake acts on
/// evidence, like every gate here. `n` bounds how many are kept. There is no in-band off value — a cap
/// of 1.0 still drops a PERFECT twin (`rho >= cap`); the off-switch is the caller not calling this.
pub fn decorrelate_keep(trails: &[&[f64]], n: usize, cap: f64) -> Vec<usize> {
    let mut kept: Vec<usize> = Vec::new();
    for (i, t) in trails.iter().enumerate() {
        if kept.len() >= n {
            break;
        }
        if !kept.iter().any(|&k| corr_tail(t, trails[k]).is_some_and(|c| c >= cap)) {
            kept.push(i);
        }
    }
    kept
}

/// (#75) Cross-sectional P-th percentile FLOOR over one cohort's values — behind the live
/// `growth_value_floor_pct` display trim (`picks::lane_split`). (#1283) The backtest's twin trim is gone:
/// the bought book is unbraked, so that is the book graded. Same
/// bargain as `decorrelate_keep` above: the shared fn owns the arithmetic and returns a plain number,
/// the callers keep their own row types. `None` = nothing to cut (knob off, or a cohort where nobody
/// carries the factor), and the caller then filters nothing rather than filtering everything.
/// Truncating index, clamped to the last element, so `p = 100` is "keep only the top value and its
/// ties" instead of an out-of-bounds panic. Sorted by `total_cmp`: a NaN in the cohort must not decide
/// whether the whole table gets cut, and `partial_cmp().unwrap()` would panic on one.
pub fn pct_floor(mut values: Vec<f64>, p: f64) -> Option<f64> {
    if p <= 0.0 || values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    Some(values[(((p / 100.0) * values.len() as f64) as usize).min(values.len() - 1)])
}

/// (#182) ONE definition of listing age (non-negotiable #4): the whole-life span of a date series in
/// years, at 365.25 days to the year. This arithmetic was spelled out inline in six places —
/// `life_cagr`, `tr_life_cagr`, `capped_life_cagr` and `life_return` below, the `age_years` binding
/// in `fetch.rs`, and (as of `(#182)`) `core::backtest_quote` — which is five chances for the number
/// `growth_min_age_years` gates on to drift between train and serve. Five of the six now read it
/// from here.
///
/// `capped_life_cagr` IS THE EXCEPTION, and deliberately: its copy feeds a `< 5.0` guard, not a
/// stored field, and routing it through here makes that comparison an EQUIVALENT MUTANT the gate can
/// never kill. `num_days()` is a whole number, so the quotient can only equal 5.0 exactly at 1826.25
/// days, which does not exist — `<` and `<=` are therefore the same function there, and no test can
/// separate them. Rewriting the line would plant a permanently un-killable mutant in every future
/// diff that touches that fn. Its guard also runs identically on both paths, so it carries none of
/// the train/serve drift risk that motivates this helper. Verified by the gate: with that line
/// repointed the run came back `1 missed` on exactly that operator and nothing else.
///
/// `None` only for an EMPTY series. A single bar is a real answer of 0.0, not missing data, and the
/// distinction matters: per non-negotiable #5 a `None` PASSES the age gate, so folding the one-bar
/// case into `None` would silently admit the youngest listings the gate exists to cut.
pub fn age_years(dates: &[NaiveDate]) -> Option<f64> {
    dates
        .first()
        .zip(dates.last())
        .map(|(first, last)| (*last - *first).num_days() as f64 / 365.25)
}

/// (#507) The CAGR cell's fill where `life_cagr` is None for age alone: the plain % since the first close,
/// NOT per year (a 2-week pop annualised reads thousands). Any age under 6 months, a single bar reads 0.
pub fn young_return(dates: &[NaiveDate], closes: &[f64]) -> Option<f64> {
    let (&first, &last) = (closes.first()?, closes.last()?);
    (age_years(dates)? < 0.5 && first > 0.0).then(|| (last / first - 1.0) * 100.0)
}

/// Whole-life endpoint CAGR (%): first close -> last close, annualized over the span of `dates`.
/// `None` under 6 months of history or on a non-positive first close — a two-point measurement off an
/// IPO week annualizes to a silly number, and a zero/negative first bar has no growth factor at all.
///
/// ONE definition for BOTH callers. The live fetch fills this from the merged (history-proxied)
/// series, `backtest_quote` from its `[..=as_of]` slice, so anything ranking on it means the same
/// thing in train and serve. The formula was inlined at the fetch site alone while the backtest left
/// the field `None`; a second copy is how those two drift.
///
/// CAVEAT worth knowing before reading a backtest number off this: on the DAILY path the slice starts
/// at the fetch window (~10y), so "life" there means "over the fetched window", not since listing.
/// Only the MAX-monthly path (`backtest ... 12`, i.e. `years >= 8`) reaches the real listing date.
pub fn life_cagr(dates: &[NaiveDate], closes: &[f64]) -> Option<f64> {
    let age = age_years(dates)?;
    match (closes.first(), closes.last()) {
        (Some(&first), Some(&last)) if first > 0.0 && age >= 0.5 => {
            Some(((last / first).powf(1.0 / age) - 1.0) * 100.0)
        }
        _ => None,
    }
}

/// (#99) `life_cagr`'s TOTAL-RETURN twin: the same endpoints with the whole-window dividend sum added
/// to the ending price. LOWER BOUND — the payout is added, not reinvested, so a true reinvested total
/// return compounds higher. Same guards as [`life_cagr`], so the two are `None` in exactly the same
/// cases and their difference is always a like-for-like comparison.
///
/// ONE definition, and that is the point of it existing: this arithmetic lived inline in `fetch.rs` and
/// was therefore LIVE-ONLY, which is why the dividend leg has never been in a backtest. `backtest_quote`
/// now fills the same field from the as-of slice through this fn, so the number means the same thing in
/// train and serve.
pub fn tr_life_cagr(dates: &[NaiveDate], closes: &[f64], divs_sum: f64) -> Option<f64> {
    let age = age_years(dates)?;
    match (closes.first(), closes.last()) {
        (Some(&first), Some(&last)) if first > 0.0 && age >= 0.5 => {
            Some((((last + divs_sum) / first).powf(1.0 / age) - 1.0) * 100.0)
        }
        _ => None,
    }
}

/// (#3l/#73) `life_cagr` over the last min(age, `max_years`) years only — since (#73), the window
/// `growth_min_cagr`'s whole-life reject bar reads when `life_cagr_max_years` > 0. Two guards, both
/// deliberate, and both still right for the bar they now feed:
/// - `max_years <= 0.0` -> None (knob off; the bar falls back to the uncapped lifetime, byte-identical).
/// - age < 5y -> None. Under (#3l) this kept the WINDOW swap from widening the ranked pool; under
///   (#73) it keeps a 6-month-old on a bull tear from clearing a proven-compounder bar on a "CAGR"
///   no gate ever validated. Same guard, same reason, other side of the score.
/// The window starts at the first bar AT/AFTER `last − max_years`, so a name younger than the cap
/// keeps its whole life (min(age, cap)) and the cut lands on a real close, never an interpolation.
pub fn capped_life_cagr(dates: &[NaiveDate], closes: &[f64], max_years: f64) -> Option<f64> {
    if max_years <= 0.0 {
        return None;
    }
    let (first, last) = dates.first().zip(dates.last())?;
    if (*last - *first).num_days() as f64 / 365.25 < 5.0 {
        return None;
    }
    let cut = *last - chrono::Duration::days((max_years * 365.25) as i64);
    let start = dates.partition_point(|d| *d < cut);
    life_cagr(&dates[start..], &closes[start.min(closes.len())..])
}

/// (splice) First index AFTER the last redenomination splice — the caller keeps `[start..]` of every
/// parallel array. A splice is a currency/denomination glue joint in a vendor series (MXN head on a
/// GBP tail, a ÷100 GBp→GBP step): one step of ×19.6 that no real asset does, which then feeds
/// `life_cagr`/MAXDD/R² a fiction spanning the whole record. Detection is the implied WEEKLY growth
/// factor, not the raw step ratio — cached bars are unevenly spaced and a raw ratio cannot tell a
/// splice from a wide gap (NVR: ×26 across 92 days of real quarterly bars = 1.28×/wk, clean).
/// `max(days, 7)` refuses to extrapolate a sub-week gap: one ordinary −10% day would otherwise read
/// as 0.9^7 = 0.48/wk and trip the floor. Thresholds are symmetric in log space (`max` up, `1/max`
/// down) because both halves lie: an UP splice fakes a chart-topping CAGR, a DOWN splice fakes a −99%
/// collapse that silently gates a good name out. `max_weekly_rate <= 1.0` (the 0.0 "off" default
/// included) trims nothing. Crypto is the CALLER's exemption — SHIB genuinely did 13×/wk.
pub fn splice_trim_start(dates: &[NaiveDate], closes: &[f64], max_weekly_rate: f64) -> usize {
    if max_weekly_rate <= 1.0 {
        return 0;
    }
    let mut start = 0;
    for i in 1..dates.len().min(closes.len()) {
        let (prev, next) = (closes[i - 1], closes[i]);
        if prev <= 0.0 || next <= 0.0 {
            continue;
        }
        let days = ((dates[i] - dates[i - 1]).num_days() as f64).max(7.0);
        let rate = (next / prev).powf(7.0 / days);
        if rate > max_weekly_rate || rate < 1.0 / max_weekly_rate {
            start = i; // keep the first post-splice close; a later splice overrides an earlier one
        }
    }
    start
}

/// (#497) The splice bar THIS ticker is judged by: `rate`, or 0.0 (the trimmer's own "off") on a bare
/// symbol. A symbol with no `.XX` venue suffix is a US-exchange line (crypto too, already exempt at
/// every caller), and a US line never redenominates — Yahoo pre-adjusts its splits — so the only
/// steps it can show are real. MRNA's real +129% week (2026-08-17, $63 -> $145, 2.29x/wk) tripped
/// the 2.0 bar and erased 7.7 of its 7.8 years; it was the ONLY bare symbol the bar cut in the
/// 5345-series cache, against 176 suffixed lines (GBp/USD/EUR/CHF ETFs, mostly .L) it still trims.
pub fn splice_rate_for(ticker: &str, rate: f64) -> f64 {
    if ticker.contains('.') { rate } else { 0.0 }
}

/// (#263) First index AFTER the last PLATEAU — a run of byte-identical consecutive closes spanning
/// `max_flat_years` or more. The caller keeps `[start..]`, exactly as with [`splice_trim_start`], and
/// the two compose by `max`: a record can carry both lies.
///
/// THE PLATEAU IS THE SPLICE'S TWIN, not a variant of it. That trimmer catches a vendor series joined
/// with one impossible STEP; this one catches a vendor series that never moved at all — a thin
/// secondary listing whose early years Yahoo fills with a single placeholder price repeated for years.
/// Measured on the shipped long-history cache 2026-09-07: NVD.DE holds 13.0750 for 71 consecutive
/// monthly bars (2011-04 -> 2017-02, 5.9 years) and KLA.DE holds 3.267 for 104 (2011-02 -> 2019-09,
/// 8.6 years), against a longest clean run of 8 bars on ABEA.DE and AMZ.DE (the same 2008-11 -> 2009-06
/// GFC window on Xetra) and 1 on ABEC.DE and IITU.L.
///
/// IT LIES IN BOTH DIRECTIONS, which is why this is a data fix and not an admission knob. On NVD.DE the
/// flat decade drags `growth_min_cagr`'s whole-life bar to 13.9%/yr against a 19.0 floor and REFUSES
/// NVIDIA outright — the sole blocker on its gate-review line. On KLA.DE the same placeholder inflates
/// the 8Y rung to +3962% and FLATTERS a name that is ranked and sized today. Trimming answers both with
/// one rule and moves no threshold.
///
/// EQUALITY IS EXACT, and deliberately so: a placeholder repeats to the last bit, a real close does not.
/// No tolerance, no rounding — a near-flat but genuinely traded stretch is real data and must survive.
///
/// A TRAILING PLATEAU IS NEVER TRIMMED (`j + 1 < n`). There would be no post-plateau bar to keep, so
/// the answer would be "discard the whole record", and a stale LAST price is a different defect with a
/// different fix. It also keeps the returned index addressable at every call site, including the
/// point-in-time slice in `backtest_quote`, where `start <= as_of` must hold.
///
/// `max_flat_years <= 0.0` -> 0 (knob off, byte-identical). A later plateau overrides an earlier one,
/// the same precedence [`splice_trim_start`] uses: the trustworthy record starts after the LAST lie.
pub fn flat_trim_start(dates: &[NaiveDate], closes: &[f64], max_flat_years: f64) -> usize {
    if max_flat_years <= 0.0 {
        return 0;
    }
    let n = dates.len().min(closes.len());
    let mut start = 0;
    let mut i = 0;
    while i < n {
        let mut j = i;
        while j + 1 < n && closes[j + 1] == closes[i] {
            j += 1;
        }
        if j + 1 < n && (dates[j] - dates[i]).num_days() as f64 / 365.25 >= max_flat_years {
            start = j + 1;
        }
        i = j + 1;
    }
    start
}

/// (#492) The DAILY head a monthly plateau verdict condemns: the length of the series' leading run of
/// byte-identical closes, when the MAX-range monthly series of the same ticker — already cut by
/// [`flat_trim_start`] — starts after the daily window does. 0 otherwise.
///
/// THE 10Y DAILY WINDOW CLIPS A PLATEAU BELOW THE BAR THAT JUDGES IT. LLY.DE carries the (#263)
/// placeholder €44.30 from 2013-02 to 2017-11 (4.8y); the daily fetch starts 2016-10 and sees 1.1y of
/// it, under `flat_run_max_years` 2.0, so it survived and its fake 10Y leg (+2159%) bought the name full
/// `trust_factor` (18.5 vs 13.1 honest). The monthly series sees the whole run and already convicted it,
/// so this borrows that verdict and adds NO threshold of its own.
///
/// `r >= 2` because one bar is not a run; `r < n` for the same reason as the trailing guard above.
/// A monthly series the trim never touched starts no later than the daily one, so this reads 0.
pub fn clipped_head_trim(dates: &[NaiveDate], closes: &[f64], monthly_first: NaiveDate) -> usize {
    let n = dates.len().min(closes.len());
    if n == 0 || monthly_first <= dates[0] {
        return 0;
    }
    let r = closes[..n].iter().take_while(|c| **c == closes[0]).count();
    if r >= 2 && r < n { r } else { 0 }
}

/// Whole-life CUMULATIVE return %, REAL (deflated) when `infl` is given — the same treatment
/// `horizon_changes` gives its >=1Y legs, so this number is comparable to the cells it stands in for.
/// Same reason for the smoothed endpoint: a long leg is measured against `measure_endpoint`, not the
/// raw last close (`life_cagr` above predates that and keeps the raw one).
///
/// Deflated by the RECORD's own span, not by any rung's: it is the return actually earned over those
/// years. The rung it later fills is up to ~5 months longer (the YRS/leg dead band), worth ~0.7pp of
/// inflation — noise against the ~25pp nominal-vs-real gap this exists to close.
///
/// DISPLAY-ONLY: `picks::perf_fill`'s value, and nothing else. Never enters `Quote::perf`, so no gate,
/// no `long_leg`, no `spy_premium` and no `twin_groups` can reach it.
pub fn life_return(dates: &[NaiveDate], closes: &[f64], infl: Option<&BTreeMap<i32, f64>>) -> Option<f64> {
    let age = age_years(dates)?;
    let first = *closes.first()?;
    if first <= 0.0 || age < 0.5 {
        return None; // same guards as `life_cagr`: no divide by a junk first close, no <6mo "life"
    }
    let pct = (measure_endpoint(closes) - first) / first * 100.0;
    match infl.and_then(|s| inflation_compounded(s, age.round() as usize)) {
        Some(cum) => Some(real_pct(pct, cum)),
        None => Some(pct), // nominal: no series, or no inflation data covering that many years
    }
}

/// % the latest close sits below the simple moving average of the last `n` sessions (~a long-term
/// trend line; n≈1000 ≈ 200 weeks). 0 if at/above the average or history shorter than `n`. A
/// structural "cheap vs its own long trend" entry signal, distinct from the recency-biased 1Y-high
/// drawdown — buying below the multi-year trend, not just below last year's peak.
pub fn below_long_ma_pct(closes: &[f64], n: usize) -> f64 {
    if n == 0 || closes.len() < n {
        return 0.0;
    }
    let ma = closes[closes.len() - n..].iter().sum::<f64>() / n as f64;
    if ma <= 0.0 {
        return 0.0;
    }
    // (#19) deliberately the RAW last close, NOT measure_endpoint: smoothing this endpoint was
    // measured WORSE (backtest A/B at the 5-bar window: edge +115.7 smoothed vs +120.2 raw) — a
    // smoothed endpoint under-reads a fresh spike, so the overext brake docks parabolic names less.
    f64::max(0.0, (ma - *closes.last().expect("closes non-empty: closes.len() >= n >= 1 guarded above")) / ma * 100.0)
}

/// % the latest close sits ABOVE the moving average of the last `n` sessions — the mirror of
/// `below_long_ma_pct`. How far a name has run past its own long-term trend line; an
/// overextension/blow-off gauge for the growth lane (price 100% above its 200wk SMA = stretched).
/// 0 if at/below the average or history shorter than `n`.
pub fn above_long_ma_pct(closes: &[f64], n: usize) -> f64 {
    if n == 0 || closes.len() < n {
        return 0.0;
    }
    let ma = closes[closes.len() - n..].iter().sum::<f64>() / n as f64;
    if ma <= 0.0 {
        return 0.0;
    }
    // (#19) raw last close on purpose — see below_long_ma_pct; the brake must see the spike.
    f64::max(0.0, (*closes.last().expect("closes non-empty: closes.len() >= n >= 1 guarded above") - ma) / ma * 100.0)
}

/// (#833) The window `above_long_ma_pct` averages over. A name with fewer than `n` closes reads 0
/// stretch, so neither the stretch gate nor the overext brake can see a young blow-off. With `min` > 0, a
/// name holding at least `min` closes averages over all of them instead. `min` 0 = `n` always, as before.
pub fn stretch_window(len: usize, n: usize, min: usize) -> usize {
    if min > 0 && len >= min {
        len.min(n)
    } else {
        n
    }
}

/// (#505) A name listed under its `long_ma` 200-week window has no 200-week average, so ABV-MA read n/a for
/// every young stock. Display only: the signed % vs the 200-session average, the same two helpers.
/// (#1040) `long_ma` is the chart's own window, 1448 bars for a coin since (#1034): with the stock
/// 1000 here, a coin holding 1000..1447 closes had neither average and read n/a.
pub fn short_ma_pct(closes: &[f64], long_ma: usize) -> Option<f64> {
    (closes.len() < long_ma && closes.len() >= 200)
        .then(|| above_long_ma_pct(closes, 200) - below_long_ma_pct(closes, 200))
}

/// (A) R² (0..1) of a straight-line fit to LOG price over time — how STEADILY the asset compounds. A
/// smooth exponential compounder → ~1; a lumpy path that mooned-then-chopped to the same endpoint →
/// lower. Damps CAGR's endpoint-luck (a lucky start/end pair on a jagged path isn't a durable trend).
/// 0 for <2 usable points; non-positive closes are skipped (log undefined). Flat = 1 (zero residual).
pub fn trend_r2(closes: &[f64]) -> f64 {
    let ys: Vec<f64> = closes.iter().filter(|&&c| c > 0.0).map(|c| c.ln()).collect();
    let n = ys.len();
    if n < 2 {
        return 0.0;
    }
    let xmean = (n as f64 - 1.0) / 2.0; // x = 0..n-1
    let ymean = ys.iter().sum::<f64>() / n as f64;
    let (mut sxx, mut sxy, mut syy) = (0.0, 0.0, 0.0);
    for (i, &y) in ys.iter().enumerate() {
        let dx = i as f64 - xmean;
        let dy = y - ymean;
        sxx += dx * dx;
        sxy += dx * dy;
        syy += dy * dy;
    }
    if syy <= 0.0 || sxx <= 0.0 {
        return 1.0; // flat log-price = zero residual variance = perfectly "consistent"
    }
    (sxy * sxy / (sxx * syy)).clamp(0.0, 1.0)
}

/// (#14) Annualized CAGR (%) from the SLOPE of the least-squares log-price line — the same fit
/// `trend_r2` makes, returning the trend itself instead of its R². Robust to endpoint luck: one freak
/// start/end close barely moves a fitted line, unlike `cagr`, which is pure endpoint-to-endpoint and
/// so hostage to the exact first/last day. `cadence` = bars/year (252 daily, 12 monthly) annualizes
/// the per-bar log slope: CAGR = exp(slope × cadence) − 1. None for <2 usable points (log undefined /
/// degenerate fit); non-positive closes are skipped. Mirrors `trend_r2`'s loop so the two stay aligned.
pub fn trend_cagr(closes: &[f64], cadence: usize) -> Option<f64> {
    let ys: Vec<f64> = closes.iter().filter(|&&c| c > 0.0).map(|c| c.ln()).collect();
    let n = ys.len();
    if n < 2 {
        return None;
    }
    let xmean = (n as f64 - 1.0) / 2.0; // x = 0..n-1
    let ymean = ys.iter().sum::<f64>() / n as f64;
    let (mut sxx, mut sxy) = (0.0, 0.0);
    for (i, &y) in ys.iter().enumerate() {
        let dx = i as f64 - xmean;
        sxx += dx * dx;
        sxy += dx * (y - ymean);
    }
    let slope = sxy / sxx; // log-price per bar; n >= 2 distinct x puts sxx = n(n²-1)/12 > 0
    Some(((slope * cadence as f64).exp() - 1.0) * 100.0)
}

/// (C) Worst peak-to-trough decline (%) ever seen in the series — the deepest pain a holder endured.
/// One forward pass tracking the running peak. 0 for empty / never-down. Feeds the Calmar
/// (return-per-worst-pain) reward: a name that compounds hard with a SHALLOW max drawdown is durable.
/// (#566) A lone bar more than 10x off BOTH neighbours is a bad print (a GBp/GBP slip), not a price, and is
/// skipped: XMEM.L's 30.7 between 1857 and 2089 read -99% and tripped the wipeout refusal. A real crash
/// takes more than one bar, so every clean series keeps its bits. The first and last bars stand.
pub fn max_drawdown_pct(closes: &[f64]) -> f64 {
    let (mut peak, mut worst) = (f64::MIN, 0.0_f64);
    for (i, &c) in closes.iter().enumerate() {
        if i > 0 && i + 1 < closes.len() {
            let (a, b) = (closes[i - 1], closes[i + 1]);
            if c > 10.0 * a.max(b) || 10.0 * c < a.min(b) {
                continue;
            }
        }
        if c > peak {
            peak = c;
        }
        if peak > 0.0 {
            worst = worst.max((peak - c) / peak * 100.0);
        }
    }
    worst
}

/// (#1009) The step between window starts in the two rolling walks: one week of bars, which is 5
/// daily sessions and every bar of a monthly series (one bar already spans a month). It was the
/// literal 5 on both cadences, so the backtest's MONTHLY runs started a window only every fifth
/// month: the hit rate sampled a fifth of its windows, and the worst window could only read milder.
fn bars_per_week(bars_per_year: usize) -> usize {
    (bars_per_year * 5 / 252).max(1)
}

/// (consistency footers) % of rolling ~`win_years`-year windows (`bars_per_year` bars/yr — 252 daily, 12 monthly) whose
/// endpoint return is positive, stepped one week of bars at a time (`bars_per_week`) so overlapping
/// duplicates don't drown short histories. The literal buy-and-hold question: how often did N patient years
/// pay? NOMINAL, not inflation-adjusted — the footer labels say so. None = history shorter
/// than one window (no windows means no claim, never a fake 100%); a non-positive close on
/// either end skips that window (halted/bad bars).
pub fn rolling_positive_pct(closes: &[f64], win_years: usize, bars_per_year: usize) -> Option<f64> {
    let win = win_years * bars_per_year;
    let (mut pos, mut n) = (0usize, 0usize);
    for i in (0..closes.len().saturating_sub(win)).step_by(bars_per_week(bars_per_year)) {
        let (a, b) = (closes[i], closes[i + win]);
        if a > 0.0 && b > 0.0 {
            n += 1;
            pos += (b > a) as usize;
        }
    }
    (n > 0).then(|| 100.0 * pos as f64 / n as f64)
}

/// (#1277) The last ten years of `closes`, the window `trend_r2_10y` and `underwater_yrs_10y` are read on:
/// None under five years of bars, so a short record makes no claim. One definition for the live chart and
/// the backtest slice, at either bar size.
pub fn last_decade(closes: &[f64], bars_per_year: usize) -> Option<&[f64]> {
    (closes.len() >= 5 * bars_per_year).then(|| &closes[closes.len().saturating_sub(10 * bars_per_year)..])
}

/// (underwater) Longest stretch of BARS spent below the running peak, in years — MAXDD's missing
/// twin: depth says how far down, this says how LONG until back to even. An ongoing stretch counts
/// at its elapsed length (whether it's underwater NOW is the OFF-HI column's job). Non-positive
/// closes (data holes) are filtered out first; a monotonic riser legitimately reports 0.0; fewer
/// than 2 usable closes -> None.
///
/// (#223) `bars_per_year` was the literal 252 until this round, which is why the stat was DAILY-ONLY
/// and blank on every graded horizon — see the guard in [`backtest_quote`]. Both siblings
/// ([`rolling_positive_pct`], [`worst_rolling_pct`]) already took it; this one being the odd one out
/// was an omission, not a design. A DURATION converts by dividing, so there is no `daily_equivalent`
/// rescale here — that helper is the sqrt factor for AMPLITUDE stats and applying it would be wrong.
/// KNOWN CEILING: monthly bars cannot see a stretch shorter than a month, so the monthly figure
/// FLOORS short stretches to 0.0. That is a floor effect, not a bias in the long stretches this term
/// exists to punish, but the two cadences are NOT interchangeable numbers.
pub fn longest_underwater_yrs(closes: &[f64], bars_per_year: usize) -> Option<f64> {
    let px: Vec<f64> = closes.iter().copied().filter(|c| *c > 0.0).collect();
    if px.len() < 2 {
        return None;
    }
    let (mut peak_i, mut peak, mut worst) = (0usize, px[0], 0usize);
    for (i, &c) in px.iter().enumerate().skip(1) {
        if c >= peak {
            peak = c;
            peak_i = i;
        } else {
            worst = worst.max(i - peak_i);
        }
    }
    Some(worst as f64 / bars_per_year as f64)
}

/// (worst-Ny) The single worst rolling ~`win_years`-year (nominal) outcome — severity twin of
/// `rolling_positive_pct`'s frequency ("97% of windows positive; the worst one did −12%").
/// Same win/`bars_per_week` walk and skip rules: a window with a non-positive close on either end is
/// skipped; `None` when no full window exists — no claim, never a fake number.
pub fn worst_rolling_pct(closes: &[f64], win_years: usize, bars_per_year: usize) -> Option<f64> {
    let win = win_years * bars_per_year;
    let mut worst: Option<f64> = None;
    for i in (0..closes.len().saturating_sub(win)).step_by(bars_per_week(bars_per_year)) {
        let (a, b) = (closes[i], closes[i + win]);
        if a > 0.0 && b > 0.0 {
            let r = 100.0 * (b / a - 1.0);
            worst = Some(worst.map_or(r, |w: f64| w.min(r)));
        }
    }
    worst
}

/// (r11) Each COMPLETE calendar year's % return from the fetched daily window: last positive
/// close of year Y vs last positive close of year Y−1, for consecutive years only (a data hole
/// spanning a whole year breaks the chain rather than faking a multi-year "annual" number). The
/// current (partial) year is skipped — 1Y/1M columns already cover recency. Ascending year order;
/// empty when no complete pair exists (no claim).
pub fn calendar_year_returns(dates: &[NaiveDate], closes: &[f64]) -> Vec<(i32, f64)> {
    let mut last_by_year: BTreeMap<i32, f64> = BTreeMap::new();
    for (d, &c) in dates.iter().zip(closes) {
        if c > 0.0 {
            last_by_year.insert(d.year(), c); // ascending input -> keeps each year's LAST close
        }
    }
    let cur = dates.last().map_or(0, |d| d.year()); // partial year = the window's own end year
    last_by_year
        .iter()
        .zip(last_by_year.iter().skip(1))
        .filter(|((py, _), (y, _))| **y != cur && **y - **py == 1)
        .map(|((_, prev), (y, c))| (*y, 100.0 * (c / prev - 1.0)))
        .collect()
}

/// Format a number with comma thousands separators and 2 decimals (Python `{:,.2f}`).
pub fn fmt_money2(x: f64) -> String {
    let neg = x < 0.0;
    let s = format!("{:.2}", x.abs());
    let (int_part, frac) = s.split_once('.').unwrap_or((s.as_str(), "00"));
    let bytes = int_part.as_bytes();
    let len = bytes.len();
    let mut grouped = String::new();
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(*b as char);
    }
    format!("{}{}.{}", if neg { "-" } else { "" }, grouped, frac)
}

/// (#18) Bars-per-year of the series the measurement fns are currently fed: 252 (daily, the live
/// screen — the default) or 12 (the long-horizon backtest's monthly bars). The backtest sets it once
/// per run so `measure_endpoint` can convert the config's TRADING-DAYS span into the same calendar
/// span in bars — the validated smoothing window means the same amount of TIME on either cadence
/// (train == serve). shortcut: process-wide atomic, fine because one backtest run = one cadence.
static MEASURE_CADENCE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(252);

/// Called by the backtest before scoring cutoffs built on non-daily bars (12 = monthly).
pub fn set_measure_cadence(bars_per_year: usize) {
    MEASURE_CADENCE.store(bars_per_year, std::sync::atomic::Ordering::Relaxed);
}

/// (#17/#18) The MEASUREMENT endpoint: mean of the closes in the last `endpoint_smooth_days`
/// TRADING DAYS (config; 1 = the raw last close). The span converts to bars by the current cadence
/// (`span × cadence / 252`, min 1 — e.g. 105 trading days ≈ 5 months = 105 daily closes live, 5
/// monthly bars in the 12y backtest), so the smoothing covers the same calendar time on both sides
/// -> train == serve. Long-horizon measurements — ≥1Y perf/CAGR legs (`horizon_changes`), the range
/// position (`price_pct_rank`), the drawdown (`pct_from_high`) — read their "current price" here, so
/// ONE bad print (or one hot week) on screen day can't flip the range gate or swing a rank. The
/// DISPLAYED price and the short legs (1D/1W/1M, incl. the 1M knife) stay the true last close, and
/// the overext brake deliberately reads raw too (see `above_long_ma_pct`). Panics on empty input,
/// same as the `.last().unwrap()` it replaces.
pub fn measure_endpoint(closes: &[f64]) -> f64 {
    endpoint_avg(closes, span_to_bars(crate::config::endpoint_smooth_days(), measure_cadence()))
}

thread_local! {
    /// (#1494) The cadence of the one `backtest_quote` call running on this thread, if any.
    static MEASURE_CADENCE_HERE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// (#1494) The cadence `measure_endpoint` converts its span by: the running `backtest_quote` call's own, else
/// the process-wide one. The page's (#1484) parity census calls `backtest_quote` on monthly bars from a
/// daily process, and on the process-wide 252 its smoothed endpoint averaged 105 MONTHS, not 5.
fn measure_cadence() -> usize {
    MEASURE_CADENCE_HERE.get().unwrap_or_else(|| MEASURE_CADENCE.load(std::sync::atomic::Ordering::Relaxed))
}

/// (#1494) Holds a cadence on this thread until dropped, then puts back the one it replaced.
struct MeasureScope(Option<usize>);

impl MeasureScope {
    fn new(bars_per_year: usize) -> Self {
        MeasureScope(MEASURE_CADENCE_HERE.replace(Some(bars_per_year)))
    }
}

impl Drop for MeasureScope {
    fn drop(&mut self) {
        MEASURE_CADENCE_HERE.set(self.0);
    }
}

/// (#1408) The (#1393) endpoint ratio the momentum keys divide out: the smoothed endpoint over the raw last
/// close. None when the last close is not positive, or there is none. `fetch::quote_one` and
/// `backtest_quote` both read it here.
pub fn endpoint_ratio(closes: &[f64]) -> Option<f64> {
    closes.last().filter(|&&last| last > 0.0).map(|last| measure_endpoint(closes) / last)
}

/// Trading-days span -> bar count at `cadence` bars/year (252 = daily -> identity), min 1.
fn span_to_bars(span_days: usize, cadence: usize) -> usize {
    (span_days * cadence / 252).max(1)
}

/// (#833) The same conversion with no floor: 0 stays 0, so an off knob stays off (`span_to_bars` would read 1).
pub fn per_cadence(sessions: usize, cadence: usize) -> usize {
    sessions * cadence / 252
}

/// (#1034) Bars per calendar year of a live daily chart: a coin trades 7 days a week, a stock or fund
/// ~252 sessions. With 252 for a coin, its underwater years read 1.45x long and its 200-week average
/// spanned 2.74 years, while the monthly backtest scales that window to the stock's span.
pub fn daily_bars_per_year(ticker: &str) -> usize {
    if crate::picks::is_currency_quoted(ticker) {
        365
    } else {
        252
    }
}

/// Mean of the last `n` closes (n clamped to [1, len]). Split from `measure_endpoint` so the math is
/// unit-testable without the process-wide config read.
fn endpoint_avg(closes: &[f64], n: usize) -> f64 {
    let n = n.clamp(1, closes.len());
    closes[closes.len() - n..].iter().sum::<f64>() / n as f64
}

/// Percentile rank (0..100) of the LAST close within the asset's OWN fetched history: ~0 = at its
/// all-time low, ~100 = at its all-time high. Self-normalizing across assets of wildly different
/// amplitude (BTC vs a penny alt) and robust to a single blow-off top — it's a rank, not a linear
/// (max−last)/(max−min) range one spike would distort. The buy "discount" uses 100−this (how deep in
/// its own history it trades). 0 for empty/one-point history.
pub fn price_pct_rank(closes: &[f64]) -> f64 {
    if closes.len() < 2 {
        return 0.0;
    }
    let last = measure_endpoint(closes);
    let below = closes.iter().filter(|&&c| c < last).count();
    below as f64 / (closes.len() - 1) as f64 * 100.0
}

/// % latest price sits below the period high. 0 if at/above high.
pub fn pct_from_high(prices: &[f64]) -> f64 {
    let high = prices.iter().cloned().fold(f64::MIN, f64::max);
    let last = measure_endpoint(prices);
    f64::max(0.0, (high - last) / high * 100.0)
}

/// Country/market from the ticker suffix. Crypto = global; no suffix = USA.
pub fn market_of(ticker: &str) -> String {
    if ticker.contains('.') {
        let suf = ticker.rsplit('.').next().unwrap().to_uppercase();
        return suffix_country(&suf).unwrap_or(&suf).to_string();
    }
    if crate::picks::is_currency_quoted(ticker) {
        // just "Crypto": "(global)" added nothing and a tight MARKET column clipped it to "Crypto ("
        // Suffix check, NOT any dash — BRK-B/BF-B are US share classes, not coins.
        return "Crypto".to_string();
    }
    "USA".to_string()
}

/// NUPL (Bitcoin Net Unrealized Profit/Loss) market-sentiment zone. Standard bands: below 0 the
/// market is underwater (capitulation); above ~0.75 it's historically frothy (euphoria). A whole-
/// market gauge, not a per-coin signal.
pub fn nupl_zone(nupl: f64) -> &'static str {
    match nupl {
        x if x < 0.0 => "Capitulation",
        x if x < 0.25 => "Hope/Fear",
        x if x < 0.5 => "Optimism/Anxiety",
        x if x < 0.75 => "Belief/Denial",
        _ => "Euphoria/Greed",
    }
}

/// GICS sectors counted as "tech" for screen's tech-only buy table. Apple/MSFT/NVDA are
/// Information Technology; Google/Meta/Netflix are Communication Services. (Amazon & Tesla are
/// GICS Consumer Discretionary, so they DON'T appear — add that sector string here to include them.)
/// Does `haystack` pass the configured `sectors` filter? Empty filter = keep everything (the default,
/// "fetch all sectors"); otherwise a case-insensitive substring match against ANY keyword. Used on
/// BOTH a stock's GICS sector string and an ETF's fund name (funds carry no GICS), so a single
/// keyword like "Technology" catches the GICS "Information Technology" AND an ETF named
/// "...Technology...". To fetch only tech, set `sectors: [Technology, Communication, Semiconductor]`.
pub fn sector_matches(haystack: &str, sectors: &[String]) -> bool {
    sectors.is_empty()
        || sectors.iter().any(|s| haystack.to_lowercase().contains(&s.trim().to_lowercase()))
}

/// Parse one S&P-500 constituents CSV row -> (Yahoo symbol, GICS sector), keeping it only if the
/// sector passes the `sectors` filter (empty = all sectors). Columns: Symbol, Security,
/// "GICS Sector", ... — Symbol and Sector carry no commas in this dataset, but the Security NAME
/// can (quoted, e.g. `"Casey's General Stores, Inc."`), which shifts the sector one column right
/// under a naive split. The sector rides along so the screen can print the top table's sector mix.
/// Only the ONE quoted comma seen in this dataset is handled; a two-comma name would need a real CSV
/// parser — add one only if the sector mix ever prints another garbage label.
pub fn sector_symbol(csv_line: &str, sectors: &[String]) -> Option<(String, String)> {
    let cols: Vec<&str> = csv_line.splitn(5, ',').collect();
    let sym = cols.first()?.trim();
    let name = cols.get(1)?.trim();
    let shifted = name.starts_with('"') && !name.ends_with('"');
    // a 2-column list (Symbol,Name — e.g. the nasdaq-100 CSV) carries no sector: keep the row
    // under "other" instead of dropping it (a sector-restricted screen still excludes it).
    let sector = match cols.get(if shifted { 3 } else { 2 }).map(|s| s.trim()) {
        Some(s) if !s.is_empty() => s,
        _ => "other",
    };
    if sym.is_empty() || !sector_matches(sector, sectors) {
        return None;
    }
    Some((yahoo_equity_symbol(sym), sector.to_string()))
}

/// Yahoo symbol form for a constituent-CSV ticker. US class-share dots become dashes
/// (BRK.B -> BRK-B), but a recognized European venue suffix is ALREADY Yahoo form and must keep
/// its dot — blanket replacement turned every FTSE/DAX pond name (AAF.L, ADS.DE) into a dead
/// symbol that fetched nothing. US class letters (A/B/C) don't collide with this venue list.
fn yahoo_equity_symbol(sym: &str) -> String {
    const VENUES: [&str; 12] = ["L", "DE", "PA", "AS", "MI", "MC", "SW", "ST", "CO", "OL", "HE", "LS"];
    match sym.rsplit_once('.') {
        Some((_, suffix)) if VENUES.contains(&suffix) => sym.to_string(),
        _ => sym.replace('.', "-"),
    }
}

/// (PIT) One name's S&P 500 membership, as HALF-OPEN spans `[start, end)`; `end: None` = still a member.
/// A `Vec` per name and not one span, because names LEAVE and COME BACK — AAL, AMD, CEG, DELL and 50
/// others do — and collapsing those into `first_start..last_end` would silently readmit a name for the
/// years it was out, which is the exact bias a point-in-time universe exists to remove.
pub type MemberSpans = std::collections::HashMap<String, Vec<(NaiveDate, Option<NaiveDate>)>>;

/// Parse the point-in-time membership source: `ticker,start_date,end_date`, one row per span, an empty
/// `end_date` meaning "still in the index today". Symbols are normalised to Yahoo form on the way in
/// (`BF.B` -> `BF-B`) so a caller can look the name up with the same string it fetches history for.
/// Malformed rows are skipped, and an unrecognizable document yields an empty map — which the caller
/// then treats as "no PIT data", never as "nobody was ever a member".
///
/// HALF-OPEN IS MEASURED, NOT ASSUMED, and it was worth measuring: the same publisher also ships a
/// 5.3 MB per-date SNAPSHOT file (`date,"TICKER,…"`, 2718 change dates, 1996-01-02..2026-06-30), and
/// this 27 KB span file is only a legitimate substitute if it reproduces it. Rebuilding all 2718
/// snapshots from these spans reproduces them EXACTLY — 0 mismatched dates — when `end` is EXCLUSIVE.
/// Read as inclusive it mismatches 604 of the 2718, with 756 extra names and 0 missing: the signature
/// of an off-by-one on the last day, on the 604 dates that ARE a departure. So the small file is
/// lossless, and `sp500_member_at` below must stay half-open.
pub fn sp500_spans(csv: &str) -> MemberSpans {
    let mut out = MemberSpans::new();
    for line in csv.lines().skip(1) {
        let mut cols = line.split(',');
        let (Some(sym), Some(start)) = (cols.next(), cols.next()) else { continue };
        let sym = sym.trim();
        let Ok(start) = start.trim().parse::<NaiveDate>() else { continue };
        // A MISSING end field is "still a member"; a PRESENT but garbled one drops the row instead.
        // The difference matters: silently defaulting a bad date to None promotes a long-dead ticker
        // to a current constituent, which is a survivorship bug reintroduced by the parser itself.
        let end = match cols.next().map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(s) => match s.parse::<NaiveDate>() {
                Ok(d) => Some(d),
                Err(_) => continue,
            },
        };
        if sym.is_empty() {
            continue;
        }
        out.entry(yahoo_equity_symbol(sym)).or_default().push((start, end));
    }
    out
}

/// (#173) Union of two point-in-time membership maps — the S&P 500 spans plus whatever
/// `Urls.membership_csv` supplied. A ticker carried by BOTH keeps both sets of spans rather than one
/// overwriting the other: a name can be an S&P MidCap 400 constituent for some years and an S&P 500
/// one for others, and dropping either half would silently shorten its point-in-time life.
///
/// Sorted and deduped per ticker so the result does not depend on which source was read first —
/// `sp500_member_at` is an `any()` and would tolerate duplicates, but `pit_pool` builds the POOL from
/// `spans.keys()` and a run has to be reproducible bar-for-bar at any thread count.
///
/// Merging an EMPTY map returns the base unchanged, which is the off switch the default relies on.
pub fn merge_spans(mut base: MemberSpans, extra: MemberSpans) -> MemberSpans {
    for (ticker, spans) in extra {
        let slot = base.entry(ticker).or_default();
        slot.extend(spans);
        slot.sort();
        slot.dedup();
    }
    base
}

/// Was this name in the index on `on`? HALF-OPEN: the start date counts, the end date does not — see
/// `sp500_spans` for the 2718-snapshot check that settled which way round.
pub fn sp500_member_at(spans: &[(NaiveDate, Option<NaiveDate>)], on: NaiveDate) -> bool {
    spans.iter().any(|(start, end)| *start <= on && end.is_none_or(|e| on < e))
}

/// (#372) One constituents pond's rows, whichever shape it came in: a Wikipedia constituents page
/// (the URL's host picks) or a CSV (Symbol first, sector col 3, header skipped). Shared by
/// `fetch::constituent_ponds` and its live drift net, so the net judges the universe's own parse.
pub fn pond_rows(url: &str, text: &str, sectors: &[String]) -> Vec<(String, String)> {
    if url.contains("wikipedia.org") {
        wiki_constituents(text, sectors)
    } else {
        text.lines().skip(1).filter_map(|l| sector_symbol(l, sectors)).collect()
    }
}

/// (Item 32) Extract (Yahoo symbol, GICS sector) rows from a Wikipedia "List of S&P N companies"
/// page (the maintained source for the MidCap 400 — no living CSV exists). Anchors on the
/// `id="constituents"` table; per row, cell 0's text = ticker, cell 2's = sector. The tag-strip is
/// a dumb <...>-skipper — plenty for wiki cells. Malformed rows are skipped; an unrecognizable
/// page yields an empty vec, so the pond just drops like a failed CSV fetch (never crashes).
pub fn wiki_constituents(html: &str, sectors: &[String]) -> Vec<(String, String)> {
    let Some((_, rest)) = html.split_once("id=\"constituents\"") else { return Vec::new() };
    let table = rest.split("</table>").next().unwrap_or("");
    let strip = |cell: &str| {
        let mut out = String::new();
        let mut in_tag = false;
        for c in cell.chars() {
            match c {
                '<' => in_tag = true,
                '>' => in_tag = false,
                c if !in_tag => out.push(c),
                _ => {}
            }
        }
        out.trim().to_string()
    };
    table
        .split("<tr")
        .skip(2) // fragment before the first <tr> + the header row
        .filter_map(|row| {
            let cells: Vec<String> =
                row.split("<td").skip(1).filter_map(|c| c.split_once('>')).map(|(_, body)| strip(body)).collect();
            let (sym, sector) = (cells.first()?.as_str(), cells.get(2)?.as_str());
            if sym.is_empty() || sector.is_empty() || !sector_matches(sector, sectors) {
                return None;
            }
            Some((sym.replace('.', "-"), sector.to_string()))
        })
        .collect()
}

/// Parse the Euronext Lisbon equities DataTables payload -> Yahoo `.LS` tickers. The request
/// (`fetch_euronext_lisbon`) asks for columns `name,isin,symbol,market,...`, so each `aaData` row is
/// an array with the bare symbol at index 2 (e.g. "GALP"); append `.LS` for the Yahoo form
/// ("GALP.LS"). Keeps only plain A-Z0-9 symbols (drops empty/odd cells). Empty Vec on a missing or
/// reshaped payload — the caller then degrades to an empty leg, never a crash.
pub fn euronext_lisbon_symbols(payload: &Value) -> Vec<String> {
    payload
        .get("aaData")
        .and_then(|d| d.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    let sym = r.get(2)?.as_str()?.trim();
                    (!sym.is_empty() && sym.chars().all(|c| c.is_ascii_alphanumeric()))
                        .then(|| format!("{sym}.LS"))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// ISIN shape check (2-letter country + 9 alphanumerics + check digit) — the venue-list parsers
/// use it to drop header junk / reshaped cells without a regex dependency.
fn is_isin(s: &str) -> bool {
    s.len() == 12
        && s.chars().take(2).all(|c| c.is_ascii_uppercase())
        && s.chars().skip(2).take(9).all(|c| c.is_ascii_alphanumeric())
        && s.chars().nth(11).is_some_and(|c| c.is_ascii_digit())
}

/// Parse the SIX fund-list payload (`fqs/snap.json`, `rowData` = `[ISIN, ShortName]` arrays) ->
/// ISINs of rows that LOOK like exchange-traded funds. The FU segment mixes real ETFs with Swiss
/// mutual funds (LGT PB / Robeco share classes) and CHF-hedged clones; resolvable mutual funds
/// would be force-classified as ETFs downstream, so keep only names carrying an "etf" or "ucits"
/// token. Misses short-named clones ("X GL GOV 3D CHF") — CHF classes of strategies whose main
/// line the pond already has. Empty Vec on a missing/reshaped payload.
pub fn six_fund_isins(payload: &Value) -> Vec<String> {
    payload
        .get("rowData")
        .and_then(|d| d.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    let isin = r.get(0)?.as_str()?.trim();
                    let name = r.get(1)?.as_str()?.to_lowercase();
                    (is_isin(isin) && (name.contains("etf") || name.contains("ucits")))
                        .then(|| isin.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Parse the Euronext ETF-list ("track") DataTables payload -> ISINs. Same request shape as
/// `euronext_lisbon_symbols` (columns `name,isin,symbol,market`), but here the useful cell is the
/// ISIN at index 1 — the symbol is venue-local and useless to Yahoo, so the caller bridges
/// ISIN -> Yahoo symbol exactly like the Börse Frankfurt rows. Keeps only ISIN-shaped cells
/// (2 letters + 9 alphanumerics + check digit). Empty Vec on a missing/reshaped payload.
pub fn euronext_track_isins(payload: &Value) -> Vec<String> {
    payload
        .get("aaData")
        .and_then(|d| d.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|r| {
                    let isin = r.get(1)?.as_str()?.trim();
                    is_isin(isin).then(|| isin.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

/// ISIN/domicile prefixes an EU retail account cannot buy a fund from (PRIIPs — no KID). Read by the
/// FIRDS funnel, which screens thousands of US/CA/Asia funds listed on EU MTFs out of the dumps, and
/// (#102) by the CORE admission rule's UCITS leg: "not on this list" is this file's ONE definition of
/// a fund domicile a European can hold, and two readers of it must not drift into two lists.
/// (#1037) The UCITS leg alone also refuses CH, GB, JE, GG and XS, which are not EU domiciles; they
/// stay off this list because the FIRDS funnel keeps Swiss funds in the pond.
pub const NON_EU: [&str; 17] = [
    "US", "CA", "HK", "JP", "SG", "KY", "AU", "IL", "ZA", "TW", "KR", "IN", "TH", "MY", "CN", "BM",
    "VG",
];

/// Is this ETF name a GEOGRAPHIC market index (the kind you anchor a 20-year hold on), as opposed to
/// a single-sector / thematic / factor tilt? True = carries a geography token AND no narrow token, so
/// "S&P 500 Information Technology" (has "s&p 500" but also "information"/"technolog") is correctly
/// NOT a core, while "Vanguard S&P 500 UCITS ETF" is. Name-token heuristic — lowercased, substring
/// match, same style as the venue-list funnels above. See `GEO` for the rule and what it replaced.
#[cfg(test)]
pub fn is_broad_index_name(name: &str) -> bool {
    geo_tier(&name.to_lowercase()).is_some()
}

/// How many breadth tiers `hold_breadth_tier` can return. Anything sizing a per-tier array MUST read
/// this — `hold_core_list` indexed a hardcoded `[0u8; 3]` by tier, so a fourth tier was an
/// index-out-of-bounds panic rather than a display bug.
pub const HOLD_TIERS: usize = 13;

/// (round 118) The CORE admission rule, ONE table, read through `geo_hit` by both the breadth leg of
/// `hold_miss_leg_with` (does it match at all) and `hold_breadth_tier` (which tier) — they cannot
/// drift apart the way two parallel lists would. A name qualifies iff it names a GEOGRAPHIC
/// partition of the market and carries no NARROW token.
///
/// THE RULE IS GEOGRAPHY, NEVER INDUSTRY OR STYLE. A region is a sleeve you can hold for 20 years;
/// an industry, a factor, a screen or a currency hedge is a bet on being right about something. That
/// line is what keeps this list from growing without limit now that it admits slices at all.
///
/// THIS REPLACES "a regional exclusion is a bet, not the whole market", which is why `world ex`,
/// `acwi ex` and `ex-usa` moved OUT of NARROW: US + World-ex-US is a perfectly good partition, and
/// the old rule barred it while admitting MSCI World (developed only) and the S&P 500 (US only) —
/// slices by any honest reading. The list stopped being "one fund forever" the day it had three
/// tiers; this makes that explicit instead of pretending otherwise.
///
/// CAP-BREADTH WAS CONSIDERED AND REJECTED: admitting IMI / all-cap / small-cap as a "coverage"
/// dimension cannot, by geography alone, tell "ACWI IMI" (broad, happens to include small caps) from
/// "MSCI World Small Cap" (a size TILT). `small` and `mid cap` therefore stay in NARROW. Revisit only
/// with an explicit completes-a-partition test, not by adding tokens.
///
/// ORDER MATTERS — first match wins, and a token that is a SUPERSTRING of another must come first.
/// Two real collisions: "msci world ex usa" contains "msci world" (would rank an ex-US sleeve AS
/// developed, i.e. above MSCI World itself), and "ftse developed europe" contains "ftse developed".
/// Both are pinned by tests.
///
/// (#215) THREE SPELLINGS, ONE RECEIPT — `prime global` (1), `ftse japan` (6), ` us equity` (3).
/// Sourced by reading the WHOLE `GEO blind spot` list rather than the top 15 by AUM the run prints:
/// 47 funds clear every admission leg but this one, and they sort 29 BOND funds, 13 single-country
/// or narrow-regional names (DAX x4, Euro Stoxx 50 x3, MSCI EMU x2, FTSE 100, Korea, India, China)
/// and just 5 broad-equity names. Two of those 5 are DELIBERATELY LEFT BLIND, because a fund must
/// land in the tier its index actually tracks and neither could be verified offline:
/// L&G Global Equity (LGGL.L, EUR 1.5B) — tier 0 or 1 unresolved — and Vanguard FTSE North America
/// (VNRA.L, EUR 2.7B), whose US+Canada geography is not any sleeve here. Guessing either is a
/// misfile, so they stay in the blind spot with this note as the pointer.
///
/// THE BOND HAZARD IS THE WHOLE RISK OF THIS ROUND, and it is structural: `NARROW` carries no bond
/// token and there is NO asset-class leg, so GEO alone is what keeps fixed income out of an equity
/// table. The blind spot holds `iShares Global Aggregate Bond` — live proof that a generic "global"
/// token would admit bonds. Hence specific tokens only, and the bond/single-country negative pins in
/// `pure_logic` are the guard, not decoration.
///
/// MEASURED 2026-09-02, live `screen`, control and probe on an IDENTICAL pond (`4797 from cache`,
/// 4584 EU-buyable ETFs, both runs — the clean pair (#213) and (#214) both had to argue around).
/// 26 rows both sides, and every swap is family-for-family: each fund evicted was the SECOND of a
/// family the sleeve already showed, each admitted is a family it showed none of.
///
///     developed  OUT SPPW.DE MSCI World 0.12% EUR 17.1B  IN F50A.DE Prime Global 0.05% EUR 2.8B
///     US         OUT WEBH.DE MSCI USA   0.03% EUR  3.7B  IN LGUS.L  L&G US Eq    0.05% EUR 1.3B
///     Japan      OUT DBXJ.DE MSCI Japan 0.12% EUR  5.6B  IN VJPA.DE FTSE Japan   0.10% EUR 1.4B
///
/// Net TER across the three: -0.07pp, i.e. the table got CHEAPER as well as more diversified. Sleeve
/// families went developed 2f->3f, US 2f->3f, Japan 1f->2f; blind spot 47 -> 44; QUALIFIED 48 -> 51.
///
/// THE SAFETY PROOF IS THE +3, NOT THE 44. Leg 0 newly admitted 44 names, but QUALIFIED rose by
/// exactly 3 — the other 41 die on TER (+22), replication (+15), Acc (+2) and AUM (+2). NO bond
/// fund qualified, which is the outcome the guard exists to produce. Re-check that +3 against the
/// blind-spot delta on any future token: they must move together.
///
/// NOT GRADEABLE by backtest, same as (#203)/(#211)/(#213): `backtest::stamp_asset_class` fills only
/// name/instrument_type/sector, so every backtest quote dies on its TER leg and no walk reaches this
/// lane. Judgement-plus-live-diff.
///
/// REVERT: drop the three tokens. That returns 47 to the blind spot and puts SPPW/WEBH/DBXJ back.
/// Revert an INDIVIDUAL token if a later pond has it admit a bond, a commodity or a single-country
/// index, or file a fund in a tier its index does not track.
const GEO: [(&str, u8); 40] = [
    // 4 = ex-US sleeves. FIRST, because every one of them contains a broader token.
    ("acwi ex", 4), ("world ex", 4), ("ex-usa", 4),
    // 5 = Europe. "ftse developed europe" precedes the generic "ftse developed" below.
    // (#237) …and the EX-UK spelling precedes the plain one, for the reason the whole block is
    // ordered: `hit` is a bare `contains` and `geo_hit` takes the FIRST match, so
    // "FTSE Developed Europe ex UK" was swallowed by "ftse developed europe" and keyed the SAME
    // family. That collapsed a real exposure into a wrapper — the UK is roughly a fifth of
    // developed Europe, so ex-UK is an allocation decision and not another packaging of one index.
    // MEASURED 2026-09-04 by this round's benchmark census: the Europe sleeve reads 11 (3f, 6b/1?),
    // and `ftse developed europe index` (VWCG.DE) and `ftse developed europe ex uk index` (VERE.DE)
    // are two of those six — the exact case [`family_first_order`]'s doc names as the coarse key's
    // known cost. BOTH TOKENS SIT AT TIER 5, so the added reach cannot misfile: any conceivable
    // over-match lands on the rung it would have landed on anyway ((#234)'s argument, verbatim).
    ("ftse developed europe ex uk", 5),
    ("ftse developed europe", 5), ("msci europe", 5), ("stoxx europe 600", 5),
    // 6 = Japan
    // (#215) "ftse japan" is the PUREST form of (#203)'s finding: the sleeve already exists and GEO
    // simply could not spell it. Vanguard FTSE Japan (VJPA.DE, EUR 1.4B, 0.10%) sat in the blind
    // spot beside three MSCI/TOPIX trackers. It also gives tier 6 a SECOND index family, which is
    // what lets (#214)'s family-first fill reach it in a sleeve whose supply (4) exceeds its cap.
    // (#243) …and the THIRD family, which (#215) could not see because it counted spellings rather
    // than universes. Tier 6 carries THREE universes — FTSE Japan, MSCI Japan and MSCI Japan IMI
    // (IJPA.L, `msci japan investable market index`, large+mid+SMALL) — under only TWO keys, because
    // "iShares Core MSCI Japan IMI" contains "msci japan" and falls into the same family as the
    // three plain wrappers. IDENTICAL DEFECT TO (#238)'s emerging sleeve, and the same remedy: the
    // shipped table ALREADY prints the three right rows (VJPA.DE, IJPA.L, JPJY.PA) — by TER luck,
    // because best-of-`msci japan` happens to be the IMI fund. Any TER move making DBXJ.DE or
    // LCJP.L the best of that key silently drops the IMI universe. This token makes it STRUCTURAL.
    // Placed BEFORE "msci japan" because GEO is first-match: the narrow spelling must win or the
    // broad one swallows it. The universe argument is (#207)'s for ACWI IMI, verbatim.
    ("japan imi", 6),
    // (#281) …and the FOURTH universe, by the same argument (#243) makes for the third. Amundi's
    // Prime range tracks Solactive GBS Japan, not MSCI or FTSE or TOPIX, and "Amundi Prime Japan"
    // (PRAJ.DE, EUR 0.6B, 0.05%) is the CHEAPEST Japan fund in the pond and sat in the blind spot
    // because no token spells it. The spelling is issuer-scoped on purpose and the precedent is
    // already in this table: tier 1 carries "prime global" for exactly this range. A bare "japan"
    // is REFUSED for (#227)'s reason — every "ex Japan" name in the pond contains it.
    ("prime japan", 6),
    ("msci japan", 6), ("topix", 6), ("ftse japan", 6),
    // 7 = Asia-Pacific. (#213) SPLIT OUT OF JAPAN, which was the one sleeve holding two disjoint
    // geographies. Because the per-sleeve cap ranks on TER *inside* a sleeve, a 0.20% Pacific fund
    // lost the sort to three 0.12% Japan trackers and the CORE table carried no Australia/HK/
    // Singapore row at all — the same failure `ter_cap_for` records for small caps ("a 0.35%
    // small-cap fund placed in the developed sleeve loses the TER sort to IWDA at 0.20% and is never
    // printed"), and the same one (#207) answered for tier 0. Ordered AFTER Japan on the sibling
    // rule the ladder already uses for Europe-before-Japan: regional weight, not nesting.
    //
    // (#213) "msci pac " exists to spell iShares' ABBREVIATED "Core MSCI Pac ex-Jpn" (CSPXJ.SW,
    // EUR 3.5B), which sat in the GEO blind spot because no token could reach it. Its TRAILING
    // SPACE is DEFENSIVE, not load-bearing: today the only thing it excludes is "MSCI Pacific",
    // which the next entry files at the SAME tier anyway, so no test can observe the difference.
    // It is written the way "msci em " and NARROW's "sri " are written because the failure mode is
    // real (a future "MSCI Pac<letter>" index would be swallowed silently) even though it has not
    // fired here — unlike (#211), where dropping the space genuinely misfiled a EUR 3.9B fund.
    //
    // The sleeve is labelled "Asia-Pacific" and NOT "ex-Japan" deliberately: plain MSCI Pacific
    // INCLUDES Japan, so an ex-Japan label would over-claim on the one token that is a superset.
    //
    // MEASURED 2026-09-02, live `screen`, control and probe BACK TO BACK in one session on the same
    // cache (`4797 from cache`, 5427 tickers, both runs). The CORE table went 25 rows -> 26, and the
    // ticker-set diff is ONE addition and ZERO removals — the pre-registered stop rule was "revert if
    // the split evicts a printed fund or leaves the new sleeve empty", and neither fired:
    //
    //     CSPXJ.SW  0.20%  EUR 3.5B  iShares Core MSCI Pac ex-Jpn   <- NEW, 16.6y, Acc, Full, IE
    //
    // Sleeve supply split `Japan/AsiaPac 4` -> `Japan 4 · Asia-Pacific 1`: the 4th name tier 6 was
    // already hiding is a JAPAN fund, so the split did not merely re-file what was there — the new
    // sleeve is filled entirely by the name `msci pac ` newly spells, and QUALIFIED moved 47 -> 48.
    // The funnel's other counts drifted between the two runs (EU-buyable 4551 -> 4574) on network
    // flakiness, NOT on this change, which is why the TICKER-SET DIFF is the attribution argument
    // here and the funnel line is not.
    //
    // JUDGEMENT-PLUS-LIVE-DIFF, NOT GRADED — no backtest quote carries a TER, so `stamp_asset_class`
    // kills every one of them on that leg and no walk reaches this lane. Same permanent
    // ungradeability as `hold_per_tier` and (#207).
    //
    // REVERT: fold tier 7 back into 6 and drop "msci pac ". That restores one mixed sleeve and puts
    // CSPXJ.SW back in the GEO blind spot, where (#213) found it.
    // (#281) …and the two spellings tier 7 still could not reach, both found in the (#203) blind
    // spot. "MSCI AC Asia ex Japan" and "AC Asia Pacific ex Japan" are NOT the plain MSCI Pacific
    // this sleeve already holds: Pacific is developed-only (Australia, HK, Singapore, NZ), where the
    // AC spellings add emerging Asia — China, Taiwan, Korea, India. Different universes, so under
    // (#272)'s benchmark key they are different families and (#214)'s family-first fill can reach
    // them in a sleeve running 2 funds against a cap of 6.
    //
    // PLACED BEFORE TIER 1's "ftse developed", AND THAT IS THE CORRECTNESS HALF OF THIS ENTRY.
    // "Vanguard FTSE Developed Asia Pacific ex Japan" contains "ftse developed", so it does not sit
    // in the blind spot at all — it was filing into the DEVELOPED sleeve, a regional Asia bet
    // wearing the label of a global one. Identical defect to (#222)'s "Xtrackers MSCI World
    // Utilities" reading as DEVELOPED, and it takes the same remedy: the narrow spelling must be
    // tested first or the broad one swallows it.
    ("asia pacific ex japan", 7), ("asia ex japan", 7),
    ("msci pac ", 7), ("msci pacific", 7),
    // 0 = the whole planet, DM+EM in one fund
    ("all-world", 0), ("all-country", 0), ("all country world", 0), ("acwi", 0),
    // (#281) MEASURED-REFUSED: `("ac world", 0)`, MSCI's THIRD spelling of the same planet. It is a
    // real blind spot — `hit` is a bare `contains`, "acwi" is not in "ac world", and neither
    // "all-country" nor "all country world" reaches it — but the token was built, run live, and
    // REFUSED on what it actually did. It reaches 5 pond names, and exactly one clears every other
    // leg: SCWX.DE, Scalable MSCI AC World Xtrackers, EUR 752M and 1.6 years old at 0.15%. The
    // all-world sleeve was ALREADY EXACTLY AT ITS CAP (7 supply, 7 slots), so admitting an eighth
    // candidate does not add a row — it evicts one. The sort (domicile, then TER, then AUM) picked
    // SCWX.DE over SSAC.L, iShares MSCI All Country World, EUR 31.1B and 14.9 years old at 0.20%:
    // a 5bp TER edge beating a 40x AUM gap and 13 extra years of track record. On a 20-year hold
    // that trade is backwards, and (#213) already names it — an exposure traded for a wrapper is
    // refused. MSCI ACWI stays covered three times over by SPYY.DE, SPYI.DE and ACWIA.SW, so the
    // token buys no exposure the table lacks.
    //
    // RAISING THE ALL-WORLD CAP IS NOT THE ESCAPE HATCH. (#220)/(#272) fix the cap at
    // max(shipped cap, live family count) = max(7, 6) = 7. Going to 8 to keep both funds would be
    // an argmax, which that rule exists to forbid. The underlying defect is that AUM is the
    // weakest sort term and a sleeve at its cap evicts on pennies of TER; (#235) built and
    // measured-refused the sort fix, so the remedy here is to not admit, not to re-open it.
    // (#234) ONE TOKEN FOR BOTH SPELLINGS, replacing `("global all cap", 0)`. That token could never
    // reach the fund it was written for: Vanguard spells it "FTSE Global All-Cap" with a HYPHEN and
    // `hit` is a bare `contains` with no normalisation, so VALL.L (0.07%, the broadest equity
    // universe the lane can hold and the joint-cheapest row on the table) sat in the GEO blind spot
    // through (#203), (#211), (#231) and (#233). (#231) found it and left it open; this closes it.
    //
    // NOT FIXED BY NORMALISING HYPHENS. A `.replace('-', " ")` in the lowercase step would break
    // `ex-usa`, `all-world` and `all-country`, which carry hyphens in the TOKEN itself. The defect
    // is a spelling and the fix is a spelling.
    //
    // MEASURED 2026-09-04, live `screen`: exactly FOUR funds in the pond contain "global all" —
    // VALL.L (clears), VGLD.DE (its Dist share class), and V3AA.L/V3AL.L ("ESG Global All Cap",
    // which carry the SPACE spelling the old token assumed and die on `esg` at leg 0 regardless).
    // So the widened reach admits ONE fund and every other match is refused by a leg that already
    // existed. Widening cannot misfile: `all-world` and `all-country` file at tier 0 too, so any
    // conceivable over-match lands on the rung it would have landed on anyway.
    //
    // IT PRINTS ONLY BECAUSE OF `hold_family_first`, and the receipt says so rather than implying
    // the sort earned it. VALL.L's AUM is not served by this pond, and the comparator sorts
    // `aum_shown().is_none()` SECOND — ahead of domicile and TER — so on rank alone it is last in a
    // sleeve already full at 7 and would never appear. Family-first seats the best fund of each
    // DISTINCT family in pass 1, and VALL.L is the sole member of a new FOURTH all-world family.
    // Admission therefore rests on ABSENT AUM, which (#224) made a PASS (non-negotiable #5), and
    // the row prints with `n/a` for AUM, CAGR and years — this pond serves it no price history.
    // That is thin, it is disclosed, and it is the same footing every (#224) admission stands on.
    //
    // OBSERVED: 47 CORE rows -> 49 with the country tokens; this token's own effect is ONE addition
    // and ONE removal, and the removal was pre-registered BY NAME before the run — SPP1.DE, the
    // THIRD SPDR MSCI ACWI wrapper in the sleeve, behind SPYY.DE (0.12%) and SPYI.DE (0.17%). A
    // duplicate wrapper out, a distinct universe at less than half the TER in. The all-world cap
    // stays 7: tier 0's cap is not governed by (#220) (7 against 3 families, argued separately by
    // (#207)), so raising it to 8 to avoid the eviction would be a number chosen from the outcome.
    //
    // REVERT: restore `("global all cap", 0)`. VALL.L returns to the blind spot and SPP1.DE to the
    // table.
    ("global all", 0),
    ("solactive gbs global markets", 0),
    // (#230) FTSE Global Small Cap is an ALL-WORLD index (developed + emerging), so it belongs at
    // tier 0 and not beside the US spellings below. Spelled with its provider prefix on purpose,
    // (#215)'s "specific tokens only": a bare "global small" would also swallow the pond's ACTIVE
    // global smaller-companies funds (Robeco NextGen, Jupiter Origin) and file three unrelated
    // strategies under ONE index family, which is the wrapper failure (#197) exists to prevent.
    ("ftse global small", 0),
    // 1 = developed markets
    // (#215) "prime global" spells the SAME index the line above already names — Amundi's Prime
    // range omits the index from the fund name, so "Amundi Prime Global UCITS ETF Acc" (F50A.DE,
    // EUR 2.8B, 0.05%) was unreachable though `solactive gbs developed markets` was already here.
    // DEVELOPED, not tier 0: Prime Global tracks Solactive GBS Developed Markets, and its Prime
    // sibling "Amundi Prime All Country World" (WEBN.DE) is the ACWI one and already files at tier 0
    // on `all country world` — the two must not collide, and they do not share a token.
    ("msci world", 1), ("ftse developed", 1), ("solactive gbs developed markets", 1),
    ("prime global", 1),
    // 2 = emerging markets — ABOVE the US deliberately: DM+EM spans the planet, US alone does not
    // (#211) "msci em " carries a TRAILING SPACE and must keep it: without it the token matches
    // "MSCI EMU" (UBS Core MSCI EMU, EUR 3.9B) and files a EUROZONE fund as emerging markets. Same
    // guard `NARROW`'s "sri " uses. The sub-regions it still reaches ("MSCI EM Asia", "MSCI EM ex
    // China") are refused in NARROW below, because GEO's first-match-wins ordering can express a
    // DIFFERENT TIER but never a refusal.
    // (#238) …and the two REAL indices that pair was merging get their own tokens, ordered
    // narrow-first for the reason (#237) ordered the Europe pair that way: `hit` is a bare
    // `contains` and `geo_hit` takes the FIRST match. MEASURED on a live 4568-ETF pond, every one of
    // the ten QUALIFIED tier-2 funds read by name AND by BF benchmark: SIX are MSCI Emerging Markets,
    // TWO are MSCI EM (the same index, spelled short), ONE is FTSE Emerging (`ftse emerging index` —
    // Korea sits in DEVELOPED there, a ~10% constituent difference, not a wrapper) and ONE is
    // MSCI EM IMI (`…investible market index` — large+mid+SMALL, the universe argument (#207) made
    // for ACWI IMI). So the sleeve holds THREE exposures and the key was counting TWO — splitting
    // MSCI EM across both tokens while merging FTSE Emerging and IMI into them.
    //
    // THE TABLE DOES NOT MOVE, AND THAT IS THE POINT. `hold_family_first` ships TRUE and the three
    // printed rows (HEMA.MI, EIMI.L, VFEA.DE) are ALREADY the three exposures — by luck, because
    // best-of-`emerging` happened to be an MSCI EM fund and best-of-`msci em ` happened to be the IMI
    // one. Nothing guaranteed that. Any TER move making a second MSCI EM wrapper the best of its key
    // would have silently dropped FTSE Emerging or IMI off the table. These tokens make the correct
    // outcome STRUCTURAL rather than accidental. Zero rows added, zero removed, verified live.
    //
    // THE CAP STAYS 3 AND (#220) DOES NOT SAY OTHERWISE. The census now reads 4f, but the fourth key
    // is `msci em ` — a SPELLING of the index `emerging` already keys, not a fourth exposure. (#220)
    // reads "the cap IS the family count" only while the keys partition EXPOSURES; a cap of 4 here
    // buys one more MSCI EM WRAPPER, the exact thing the caps exist to suppress. The two spellings
    // cannot be merged: dropping the trailing space from `msci em ` swallows "MSCI EMU" (see (#211)
    // immediately below) and deleting the token sends both its funds to the SINGLE-COUNTRY sleeve,
    // because `msci em ` is a COUNTRY token too.
    //
    // NOT SHIPPED, and measured on the same run: the emerging sleeve is EXHAUSTED at three. Of 285
    // EM-named EU-buyable funds only 10 qualify; the refused remainder is wrappers of these same
    // three indices, deliberate NARROW refusals (EM Asia, EM ex China, Latin America), ACTIVE and
    // "enhanced"/quant products, Dist share classes, and sovereign BOND funds. The only broad passive
    // near-misses are two Solactive EM trackers — Amundi Prime EM and L&G EM, both Acc and cheap —
    // and both die on the global EUR 1B AUM floor that (#224) and (#226) each refused to lower. So
    // no token can buy a row here, and (#215) refuses one that admits nothing.
    //
    // REVERT: delete both tokens. The sleeve returns to two keys and the same three rows — and to
    // depending on TER order to keep them the right three.
    ("ftse emerging", 2), ("em imi", 2),
    ("emerging", 2), ("msci em ", 2),
    // 3 = the US
    // (#215) " us equity" carries a LEADING SPACE and it is LOAD-BEARING, not defensive — the
    // (#211) test, not the (#213) one. `hold_name_tokens` ships OFF, so matching is bare `contains`
    // and the bare token matches "foc-us equity"; the space is the only thing between this tier and
    // every "Focus Equity" fund in the pond. Admits L&G US Equity (LGUS.L, EUR 1.3B, 0.05%).
    // "MSCI USA Equity" is NOT a collision: that reads " usa equity", which the token does not
    // match, and `msci usa` above files it at this same tier anyway.
    ("s&p 500", 3), ("msci usa", 3), ("crsp us total market", 3), ("russell 1000", 3),
    (" us equity", 3),
    // (#231) NORTH AMERICA, the last spelling the corrected blind-spot census leaves standing.
    // Vanguard FTSE North America (VNRA.L, EUR 2.7B, 0.08%, Acc, Full, IE) clears every admission leg
    // and died at leg 0 because this list had no word for its index — (#200)/(#207)/(#222)/(#230)'s
    // defect exactly, a token ABSENT rather than one matching too loosely.
    //
    // TIER 3 AND NOT A NEW TIER. North America is the US plus ~3% Canada, and the ladder has no
    // Canada sleeve, so "US + North America" is not the partition question ("em ex" and "world ex
    // europe" are refused in NARROW for failing) — it is two breadths of one geography, which tier 3
    // ALREADY mixes: `s&p 500` is large-cap and `crsp us total market` is the whole market, sitting
    // at this same tier since it existed. A separate tier would claim a sleeve for one fund.
    //
    // PROVIDER-PREFIXED, (#215)'s "specific tokens only". A bare "north america" would file MSCI
    // North America and FTSE North America under ONE family though they are different indices — the
    // wrapper failure (#197) exists to prevent, and the reason (#230) refused a bare "global small".
    // The MSCI spelling is NOT shipped here: no such fund survives to the corrected census, and a
    // token matching nothing in this pond is not the same as (#230)'s `s&p smallcap 600`, whose funds
    // exist and die on a LATER leg.
    //
    // KNOWN AND NOT FIXED: a fund named "FTSE Developed North America" would match `ftse developed`
    // above and file at tier 1, because GEO is first-match-wins and that token is broader-but-earlier.
    // No such fund is in this pond. Pre-existing to this round, recorded so the next census reads it.
    //
    // REVERT: drop the token. That returns VNRA.L to the GEO blind spot and tier 3 to three families,
    // at which point `hold_per_tier_us` stops binding and can go back to 0.
    ("ftse north america", 3),
    // (#282) …AND THE MSCI SPELLING, WHICH (#231) PRE-REGISTERED RATHER THAN REFUSED. Its words
    // were "MSCI North America must stay unspellable UNTIL A FUND OF ITS OWN IS MEASURED INTO THE
    // CENSUS", and the only reason it stayed out was that no such fund survived the corrected
    // census of that round. One does now: IVNA.DE, "Invesco MSCI North America Swap UCITS ETF USD
    // Acc", EUR 0.9B at 0.08%, sitting in this round's GEO blind spot having cleared every other
    // leg. So this is (#231)'s own condition firing, not a reversal of its judgement.
    //
    // PROVIDER-PREFIXED, WHICH IS THE WHOLE POINT. (#231) refused a BARE "north america" because it
    // would file MSCI North America and FTSE North America under ONE family though they are
    // different indices — the wrapper failure (#197) exists to prevent. Two provider-prefixed
    // tokens keep them apart, and the strings are DISJOINT: neither fund's name contains the
    // other's token, so first-match order cannot merge them and placement here is free. The test
    // block pins that separation, and (#231)'s `assert_eq!(geo_hit(...), None)` on the MSCI
    // spelling moves to `Some(3)` in the same edit — the pin was guarding the absence, and the
    // absence is what ended.
    //
    // AT 0.08% IT IS THE CHEAPEST NORTH AMERICA ROUTE IN THE POND, tying VNRA.L's TER on a
    // different index. Tier 3 for (#231)'s reason unchanged: North America is the US plus ~3%
    // Canada and the ladder has no Canada sleeve, and tier 3 already mixes breadths of one
    // geography — `s&p 500` is large-cap and `crsp us total market` is the whole market.
    ("msci north america", 3),
    // (#230) THE US SMALL-CAP INDICES, which this list could not spell. `russell 1000` has been here
    // since the tier existed and `russell 2000` never was, so every US small-cap fund in the pond
    // answered `geo_hit` = None and died at leg 0 — refused for want of a geography, not for being a
    // size tilt. (#229)'s census found 22 of 62 small-cap ETFs in exactly that hole. Same defect as
    // (#200)/(#207)/(#222): a token ABSENT from the list, not one matching too loosely.
    //
    // These CANNOT leak a size tilt into the broad US sleeve, and the reason is `NARROW`, not luck:
    // every Russell 2000 / S&P SmallCap 600 name in this pond also carries the word "small", which
    // `narrow_hit` returns FIRST in array order, so `geo_tier` refuses them at tier 3 and only
    // `size_sleeve_tier` can readmit them — the same GEO-gives/NARROW-takes-back path XXSC.DE walks.
    // THE HAZARD IS A NAME THAT OMITS "SMALL": "iShares Russell 2000 UCITS ETF" would reach the broad
    // US sleeve, and no such fund exists here today. REVERT the individual token if one appears.
    ("russell 2000", 3), ("s&p smallcap 600", 3),
];

/// sector/thematic/tilt tokens that disqualify a geographic core: single sectors (Nasdaq-100 is a
/// tech concentration), ESG/SRI screens (a filtered subset), factor tilts
/// (value/momentum/quality/min-vol/equal-weight), size tilts, and currency-hedged classes (hedge-cost
/// drag ≈ the interest-rate differential/yr — not the canonical hold).
/// "minimum vol" + " pab": live CORE receipts — funds spell the tilt out ("MSCI World Minimum
/// Volatility") or abbreviate the ESG screen ("MSCI World PAB" = Paris-Aligned Benchmark), and the
/// "min vol"/"paris" tokens miss both. " pab" keeps its leading space so a name merely containing
/// the letters (e.g. a provider string) can't false-positive.
/// (#200) "industrial" was MISSING, and that is a different defect from the mid-word accident
/// (#195) tested for — a token absent from the list, not one matching too loosely. Without it
/// `geo_tier` read "Xtrackers MSCI World Industrials" as a DEVELOPED sleeve and "SPDR MSCI Europe
/// Industrials" as a EUROPE sleeve, so two single-sector funds were admitted to a table whose own
/// header calls itself "broad geographic sleeves". Found by (#197) while lifting `hold_per_tier`:
/// both sat among the 22 rows the ≤3/sleeve cap hides, which is why the printed table never showed
/// the bug and no receipt caught it. NDUS.L clears every other leg on live facts (TER 0.18%, AUM
/// €1.24B), so this token is the only thing standing between it and the CORE list.
const NARROW: [&str; 66] = [
    "technolog", "information", "info tech", "financ", "semiconduct", "health", "energy",
    "industrial",
    // (#222) THE REST OF GICS. `(#200)` found "industrial" missing and named the defect exactly — a
    // token ABSENT from the list, not one matching too loosely — then fixed the one name it had
    // found. The list was FIVE sectors short, not one. Utilities, Materials, Consumer Staples and
    // Consumer Discretionary had no spelling here, so `geo_tier` read "Xtrackers MSCI World
    // Utilities" as a DEVELOPED sleeve and "SPDR MSCI Europe Consumer Staples" as a EUROPE one:
    // (#200)'s own sentence, still true for the four sectors it did not enumerate. ONE "consumer"
    // covers both consumer sectors — they are two GICS slices, but neither is a geography and the
    // distinction buys nothing here.
    "utilit", "material", "consumer",
    // (#276) THE SUPERSECTOR NAMES, and the reason (#222) was still five short after enumerating
    // "the rest of GICS": the STOXX Europe 600 sector suite does not spell GICS. It splits
    // Financials into Banks and Insurance, and names Basic Resources, Automobiles & Parts and Real
    // Estate outright — so `financ` never matched "STOXX Europe 600 Banks", and the fund read as a
    // broad EUROPE sleeve. This is (#200)'s defect verbatim, a token ABSENT rather than loose, found
    // the same way for the third time.
    //
    // LIVE AND PRINTING when this shipped: "Invesco STOXX Europe 600 Optimised Banks" (SC0U.DE) held
    // one of the FIVE Europe sleeve slots, between iShares Core MSCI Europe and Amundi Core Stoxx
    // Europe 600 — a fifth of a sleeve whose header says "broad geographic" spent on one industry.
    // A census of the cached pond puts 20 funds behind these five tokens, across tiers 3 and 5.
    //
    // "banks" IS PLURAL ON PURPOSE, and this is (#227)'s "NEVER a bare `uk` token" applied to a new
    // word: `hit()` is a bare `contains` while `hold_name_tokens` ships false, and the pond holds
    // "DZ BANK MSCI World", "DZ BANK S&P 500" and "DZ BANK EURO STOXX 50" — three genuinely broad
    // trackers a `bank` token would evict on their ISSUER's name — plus a whole shelf of
    // "development bank bonds". None of them contains "banks". The regression test pins all three.
    //
    // (#222) recorded "real estate", "property" and "reit" as probed and NOT shipped for reaching
    // zero funds. THAT IS AMENDED HERE for "real estate" only, on a fresh census: it now refuses
    // three funds out of geographic sleeves, XDER.L and XREA.DE among them, which became visible
    // only after (#274) taught the tokeniser their `1C` share class. "property" and "reit" are still
    // NOT shipped and still reach zero — (#215)'s "specific tokens only" stands for those two.
    "banks", "insur", "basic resource", "automobil", "real estate",
    "sector", "select", "nasdaq", "small", "mid cap", "communicat", "biotech",
    "esg", "sri ", "socially responsible", "screened",
    "sustainab", "paris", " pab", "climate", "islamic", "value", "momentum", "quality",
    "equal weight", "min vol", "minimum vol", "hedged",
    // (#211) EM SUB-REGIONS. `("msci em ", 2)` above is what makes these reachable at all, and a
    // sub-region is not the tier it would inherit: "EM Asia" is a region inside a region, and
    // "EM ex China" excludes the largest constituent of the index it names, which is a bet rather
    // than a partition (there is no China sleeve to complete it with — unlike ex-USA, which round
    // 118 admitted at tier 4 precisely because US + World-ex-US IS one). Revisit with a tier, not
    // by deleting these.
    // (#235) …and "em ex" is the ABBREVIATED spelling ONLY. Amundi writes the same carve-out out in
    // full — "Amundi MSCI Emerging Ex China UCITS ETF Acc" (EMXC.L, €4.2B, 0.15%) — and "emerging ex
    // china" contains no "em ex" substring, so the fund walked into the BROAD emerging sleeve that
    // (#211) had already decided it may not occupy. The policy was right and only the reach was
    // short: the pin one screen down has asserted the abbreviated name is refused since (#211).
    // IDENTICAL DEFECT CLASS TO (#234)'s "Global All-Cap" hyphen — one issuer's spelling of an index
    // the vocabulary already holds an opinion about. Found by (#235)'s REFUSED domicile arm, which
    // reordered the sleeve enough to print it; LATENT on the shipped lane, where EMXC.L is buried by
    // the domicile bucket and the live table does not move. Fixed anyway, for the reason (#216)
    // fixed three inert names one screen up: a sleeve one cost tick away from printing a country bet
    // is a bug whether or not it is firing today.
    "em asia", "em ex", "emerging ex",
    // (#216) THE SAME ARGUMENT ONE LEVEL UP, found by probing why the ex-US sleeve sits at 2 of 3.
    // `("world ex", 4)` is a wildcard for "world ex <anything>", and the live pond holds three names
    // it was filing in a US-relative sleeve. "World ex Europe" and "World ex EMU" are BETS, not
    // partitions, by the test the "em ex" note above already states: there is no Europe-complement
    // sleeve to rebuild the world with, whereas US + World-ex-US IS one, which is why "ex-usa"
    // stays. "World ex Mega Cap" is not geography at all — it is a SIZE tilt, and belongs beside
    // "small" and "mid cap" for the reason those are here.
    //
    // Tightening the GEO token to "world ex us" was written first and REVERTED: it relocates the
    // misfile rather than removing it (every one of these also contains "msci world", so they fall
    // straight through to tier 1) and it costs Vanguard FTSE All-World Ex-U.S. its only token.
    // NARROW runs BEFORE `geo_hit`, so refusing here is what actually keeps them out of every tier.
    //
    // INERT TODAY, DELIBERATELY FIXED ANYWAY: all three die on the TER leg in this pond, so no row
    // moves. Two of them (CE8.PA, CM9.PA) are 0.35% against a 0.25% cap and never will. WXMEG.SW is
    // the live hazard — it dies only on "TER unknown", so a pond that serves UBS a TER files a
    // mega-cap-excluding size tilt in the ex-US GEOGRAPHIC sleeve.
    //
    // REVERT: drop the three tokens. That returns CE8.PA/CM9.PA/WXMEG.SW to tier 4. Revert an
    // INDIVIDUAL token if it ever refuses a fund whose index IS a world-minus-US partition.
    "world ex europe", "world ex emu", "ex mega cap",
    // (#222) THE BOND HOLE (#215) LEFT OPEN. That round states the risk in its own words — "NARROW
    // carries no bond token and there is NO asset-class leg, so GEO alone is what keeps fixed income
    // out of an equity table" — and pins four bond funds to prove it. Every one of those four is
    // geographically UNSPELLABLE, which is why the hole survived its own guard: a bond fund that DOES
    // carry a GEO token walks straight past it. Vanguard USD Emerging Markets Government Bond
    // (VDEA.L, EUR 754M) matches `emerging`, reaches the EMERGING EQUITY sleeve today, and is refused
    // by the AUM floor and nothing else. "bond" alone catches every such name in this pond — the
    // blind spot's Treasury/Aggregate/Corporate funds all carry it too — and "treasury", "aggregate"
    // and "gilt" were probed separately and returned ZERO, so they are not shipped.
    //
    // ...AND THE HEDGE SPELLINGS. "hedged" has been here since the sleeve existed, but UBS spells it
    // `hEUR` and State Street spells it `EUR H Acc`, so four UBS Core funds and one SPDR reach a
    // GEO sleeve wearing a currency wrapper the token was written to refuse. Same defect as (#207)'s
    // missing GEO spellings: the rule was right, the vocabulary was short. " h acc" carries its own
    // leading separator for the reason " pab" and " us equity" do — `hold_name_tokens` ships OFF, so
    // the match is a bare `contains` and that space is the whole guard against a "CH Acc" share class.
    "bond", "heur", " h acc",
    // (#234) STYLE, NOT GEOGRAPHY — the gap that let a factor tilt sit in a GEOGRAPHIC sleeve.
    // NARROW spells "value", "quality", "momentum" and "equal weight" but never spelled the fifth
    // style anyone screens on, so `geo_tier` read "iShares Russell 1000 Growth" as a US SLEEVE fund.
    // That is (#200)'s defect class verbatim — a token ABSENT rather than one matching too loosely —
    // and it is what `geo_tier`'s own doc means by "THE RULE IS GEOGRAPHY, NEVER INDUSTRY OR STYLE".
    //
    // MEASURED 2026-09-04, live `screen`: 41 funds in the pond carry the word and EXACTLY ONE is
    // geo-tiered, tilt-free and clears every remaining leg — R1GR.AS (EUR 1.1B, 0.18%), which is the
    // whole `russell 1000` family at tier 3. So the token refuses ONE fund and costs nothing else.
    //
    // APPENDED, NOT INSERTED, and that is load-bearing: `narrow_hit` returns the FIRST token in
    // NARROW ORDER, so a token placed earlier would re-file every "Quality Dividend Growth" fund
    // from "quality" to "growth" and move them out of the FACTOR sleeve. At the end it cannot
    // preempt any existing verdict, and the census's "refused FIRST on this token" convention holds.
    //
    // NOT ADDED TO `FACTOR`: the factor sleeve reads FACTOR_GEO = [0, 1], and the same run found
    // ZERO growth funds at tier 0 or 1. A FACTOR entry would be a token that admits nothing, which
    // is what (#215) and (#222) settled against.
    //
    // REVERT: drop the token. That returns R1GR.AS to tier 3 and the US sleeve to five families.
    "growth",
    // (#240) THE MISFILES THE TER LEG WAS HIDING. `core::NARROW`'s (#216) block already records one
    // — WXMEG.SW, which "dies only on TER unknown", so "a pond that serves UBS a TER files a
    // mega-cap-excluding size tilt in the ex-US GEOGRAPHIC sleeve". `hold_allow_unknown_ter` IS that
    // pond, arrived: the leg stops hiding them, so they must be spelled. Live census 2026-09-05, run
    // twice: SEVEN unknown-TER funds clear every other leg, and THREE of the seven are misfiled.
    //
    // "latin america" — LAMT.AS (iShares MSCI EM Latin America, EUR 2.1B) matches the GEO key
    // "msci em " and files a ONE-REGION fund in the EMERGING sleeve. Exactly the shape "em asia" and
    // "emerging ex" were added for; the vocabulary was short by one region. Collateral scan: 7 funds
    // in the pond carry it, ZERO of them qualify today, so the token refuses one fund and costs
    // nothing. The bare word "latin" was measured too and REJECTED — it matches MWEP.L, a qualifying
    // Europe fund, mid-word. (#195)'s substring hazard, caught by measuring instead of assuming.
    //
    // "internet" — KWEH.L (KraneShares CSI China Internet, Acc, IE) files a SINGLE-THEME fund in the
    // single-country sleeve on its China token. A sector list that spells "semiconduct" and
    // "biotech" but not this one is (#200)'s defect class again. 15 in the pond, ZERO qualify today.
    //
    // "russell 2000" — RU2K.L (iShares Russell 2000 Swap, Acc, IE) is a US SMALL-CAP index filing at
    // GEO tier 3, the US BROAD sleeve, because its name never says "small". WXMEG.SW's shape
    // precisely, one size class over. IT IS IN `SIZE` AS WELL, so the fund is RE-FILED into the
    // small-cap sleeve rather than deleted — a Russell 2000 fund is what that sleeve is for, and
    // (#215) asks a token to earn its place by what it MOVES, not by what it refuses.
    //
    // APPENDED, NOT INSERTED, for (#234)'s reason verbatim — `narrow_hit` returns the FIRST token in
    // NARROW order and the census's "refused FIRST on this token" convention depends on it. Here it
    // is also the ZERO-REMOVALS guard: R2US.L (SPDR Russell 2000 US Small Cap, EUR 4.6B) is the ONE
    // qualifying fund carrying "russell 2000", it is a printed CORE row, and its name ALSO carries
    // "small". "small" sits at index 14 and wins the first-match, so R2US.L keeps its `SIZE` rescue
    // and its row. Had this token been inserted ahead of "small", `size_sleeve_tier`'s first
    // conjunct would still have passed (both are in `SIZE`) — but the pin below asks the question
    // the ordering answers, so a later reorder cannot break it silently.
    //
    // REVERT: drop the three tokens and the `SIZE` entry together. That returns LAMT.AS to the
    // emerging sleeve, KWEH.L to single-country and RU2K.L to the US sleeve.
    "latin america", "internet", "russell 2000",
    // (#240) THE REST OF THE HEDGE SPELLINGS. The (#216) block above opens its own last paragraph
    // with "AND THE HEDGE SPELLINGS" and adds "heur" and " h acc" because "UBS spells it `hEUR` …
    // so four UBS Core funds and one SPDR reach a GEO sleeve wearing a currency wrapper the token
    // was written to refuse". UBS spells the other three the same way and they were never added, so
    // the same defect stayed open for hCHF, hUSD and hGBP. THE ROUND THAT FOUND IT IS THE ONE THAT
    // HAD TO: the FIRST arm of `hold_allow_unknown_ter` printed WXUSCH.SW, "UBS MSCI World ex USA
    // UCITS ETF hCHF acc", into the starved ex-US sleeve — and it would have been the FIRST hedged
    // share class ever to appear in the CORE table. Measured on the same run: of the 52 rows the
    // shipped lane prints, ZERO are currency-hedged. The two that look it are not — VUKG.L is FTSE
    // 100 in GBP and SPIA.SW is the SPI in CHF, each an index quoted in its own home currency, which
    // is a denomination and not a hedge. So the lane's real policy is "no hedged classes", enforced
    // by a token list that was three spellings short of saying it.
    //
    // WHY IT COSTS NO ROW, MEASURED BEFORE IT SHIPPED: "hchf" matches five funds that qualify today
    // (ACWIS.SW, EMUCHF.SW, EURCHA.SW, SP500S.SW, WORLD.SW), "husd" two (ACWIU.SW, EMUUSD.SW) and
    // "hgbp" one (UB0E.L) — EIGHT funds of SUPPLY, and not one of them is a printed row. The three
    // tokens therefore remove eight names from a census and zero from the table.
    //
    // A EUR-based 20-year holder is the reader of this table, so a CHF-hedged class is a currency
    // bet plus a hedging cost laid over an index they wanted unhedged. That judgement is not new
    // here — it is what "hedged" has meant in this list since the sleeve existed.
    //
    // REVERT: drop the three. That returns WXUSCH.SW to the ex-US sleeve and QQQC.SW to Nasdaq-100.
    "hchf", "husd", "hgbp",
    // (#243) THE ISSUER ABBREVIATIONS THE BENCHMARK SPELLS IN FULL. Found by the cap audit, which
    // lifted all nine sleeve caps and printed every one of the 120 QUALIFIED funds. That audit's own
    // thesis — a cap hiding an exposure — was REFUSED (no sleeve holds more universes than its cap;
    // the (#243) receipt carries the census), but the uncapped table exposed the opposite defect:
    // eight funds reach a GEOGRAPHIC or SINGLE-COUNTRY sleeve because the NAME abbreviates a tilt the
    // BENCHMARK writes out in full. (#242)'s defect class exactly, and (#200)'s before it — a token
    // ABSENT from the list, not one matching too loosely.
    //
    // MEASURED 2026-09-05 over ALL 120 qualifying funds, first-match simulated against the shipped
    // 50-token list. Gross reach below, and it IS the whole collateral scan — only a QUALIFIED fund
    // can ever be printed, so those 120 are the complete population:
    //   "hdg"      2 — SPP1.DE (t0, benchmark `…100% eur hedged index`), CEUU.AS (t11, "USD Hdg")
    //   "min te"   3 — ENAM.MI (t3), EEUE.PA (t5), EEMU.PA (t11); benchmark `…filtered min te index`
    //   "leaders"  1 — 500X.AS (t3), benchmark `s&p 500 esg leaders index`; the NAME drops "ESG"
    //   "enhanced" 1 — USEE.DE (t3), "US Equity Enhanced Active" — actively managed, not an index
    //   " acc h"   1 — SPXE.MI (t3), "EUR Acc H"
    //   " eur h"   2 — SPP1.DE (already refused on "hdg"), ESEH.PA (t3), "EUR H"
    // NET: nine first-token verdicts change and EVERY ONE is None -> token, i.e. a pure refusal. Not
    // one incumbent changes sleeve, so `family_first_order` cannot reorder a saturated tilt sleeve
    // the way (#242) proved it can. ZERO of the eight is a printed row: they leave a census and not
    // the table, which is (#240)'s "eight names from a census and zero from the table" verbatim.
    //
    // " acc h" and " eur h" CARRY THEIR OWN LEADING SEPARATOR for the reason " pab" and " h acc" do
    // — `hold_name_tokens` ships OFF, so the match is a bare `contains`. They are not new policy:
    // (#222) added " h acc" for State Street's `EUR H Acc`, and these are the SAME hedged suffix in
    // the other word order (`EUR Acc H`) and with the class letter left bare (`EUR H`). The list was
    // two word-orders short of saying what it already meant.
    //
    // NARROW STAYS NAME-BASED, and XDEV.DE is why. "Xtrackers MSCI World Value UCITS ETF 1C" sits on
    // benchmark `msci world enhanced value index` and is a legitimate FACTOR-sleeve row seated by
    // (#228). Matching these tokens against the BENCHMARK — the obvious structural fix, since the
    // benchmark is what spells the tilt out — would refuse it. The vocabulary reads the NAME because
    // the name is what the issuer chose to call the product.
    //
    // NONE of the six appears in SIZE, FACTOR, SECTOR or NASDAQ, checked against those lists: a
    // narrow hit that no tilt sleeve claims returns None from `geo_tier_at`, so these can only
    // REFUSE and never re-file. That is what makes the tier-11 pair (CEUU.AS, EEMU.PA) LEAVE the
    // single-country sleeve rather than land somewhere else — the country sleeve answers only on
    // `geo_tier_at`'s fall-through, which runs only when `narrow_hit` returns None.
    //
    // APPENDED, NOT INSERTED, for (#234)'s reason verbatim.
    //
    // REVERT: drop the six. That returns SPP1.DE to tier 0, ENAM.MI/ESEH.PA/SPXE.MI/USEE.DE/500X.AS
    // to tier 3, EEUE.PA to tier 5, and CEUU.AS/EEMU.PA to the single-country sleeve.
    "hdg", "min te", "leaders", "enhanced", " acc h", " eur h",
    // (#244) GEARING AND THE OPTION OVERLAYS, MOVED HERE FROM `NASDAQ_NOT` — the round (#239)
    // pre-registered in its own words: "Closing the global hole is its own round, and this comment
    // is the receipt for it." Four of these five tokens ARE that list, relocated verbatim; only
    // "put write" is new vocabulary.
    //
    // WHAT WAS WRONG. `NARROW` spelled no gearing, so `geo_tier_at`'s fall-through filed a 2x
    // tracker in the GEOGRAPHIC or SINGLE-COUNTRY sleeve at leg 0 and left TER to refuse it one leg
    // later. (#227) pinned that placement and said so plainly. TER is the wrong leg to carry this:
    // it prices a wrapper, and a CHEAP wrapper walks straight through. The audit found both halves
    // live — CL2.PA (Amundi MSCI USA Daily (2x) Leveraged, Acc, TER 0.50%) reaches the US BROAD
    // sleeve, and QQQ5.L (Leverage Shares 5x Long Nasdaq 100, TER 0.15%) is refused by the
    // share-class leg ALONE. A daily-reset geared ETP is path-dependent enough to lose money in a
    // rising market; it is not a 20-year hold at any price.
    //
    // MEASURED 2026-09-05 by the (#244) admission-leg audit, which lifted TER, the Acc leg and the
    // AUM floor together and printed all 664 funds clearing leg 0. Those 664 ARE every fund that
    // passes leg 0 today, so the flip set is CLOSED and this is the whole collateral scan, not a
    // sample of it:
    //   flip set, Some(tier) -> None at leg 0                             57
    //     "leverage" 24 · "daily" 20 · "buffer" 7 · "covered call" 5      56   the relocated four
    //     "put write"                                                      1   SPXPW.SW, the residue
    //   by sleeve: single-country 32 · US broad 21 · developed 2 · emerging 2
    //   of all 57, funds clearing EVERY shipped admission leg              0   <- zero-removals proof
    //   of the 52 PRINTED CORE rows, rows in the flip set                  0   <- same, read off the
    //                                                                          live control table
    // MEASURED LIVE, control then arm on one warm cache, binary verified armed before any number
    // was read (a `cp -p` restore preserves the old mtime, cargo skips the rebuild and the "arm" is
    // silently a third control — that is how (#243) nearly published a forged no-op):
    //   CORE table            52 rows -> 52 rows, SAME SET and SAME ORDER, nothing added or removed
    //   QUALIFIED             119 -> 119, unmoved
    //   not broad-index       3888 -> 3947, and the other legs give back exactly those 59:
    //                         UCITS 4->0 · TER 233->181 · not Acc 179->176 · AUM 147->147
    // The closed-set prediction above was +57 and the run gave +59: the four UCITS failures are
    // geared too and are now caught a leg EARLIER, and the probe pond was 4566 against the control's
    // 4570. The prediction was made before the run and is left as written.
    //
    // "bank" WAS MEASURED AND REFUSED, and that refusal is why the population is read before a token
    // ships: it hits DZMW.DE, DZUS.DE and DZEU.DE — DZ BANK's plain MSCI World, S&P 500 and EURO
    // STOXX 50 trackers. The ISSUER is a bank. A sector token that reads an issuer's name is (#200)'s
    // defect inverted, so the Europe-600-Banks funds keep their placement and this list stays out.
    //
    // "dividend" WAS ALSO MEASURED AND NOT SHIPPED: 16 yield-tilt funds carry it with no earlier
    // narrow token, VHYA.L/VHYL.L (FTSE All-World High Dividend Yield) among them at tier 0. Every
    // one is a tilt of an index this table already owns, and every one loses the cheapest-TER sort to
    // the plain tracker it tilts — so the token would refuse a census and move no row. Taxonomy, not
    // a hazard. Recorded here so a later round need not re-measure it.
    //
    // A RELOCATION, SO `NASDAQ_NOT` IS DELETED RATHER THAN DUPLICATED (non-negotiable #4, one
    // definition). Every sleeve-rescue arm already refuses a fund carrying any OTHER narrow token —
    // `nasdaq_sleeve_tier`'s third conjunct and the same clause in `size_`/`factor_`/
    // `sector_sleeve_tier` — so once these tokens are in `NARROW` the sleeve-scoped check is
    // unreachable. That conjunct is also what makes the append AIRTIGHT where a sleeve-scoped list
    // never was: a "2x Technology" fund would have kept its SECTOR rescue.
    //
    // APPENDED, NOT INSERTED, for (#234)'s reason verbatim. A geared Nasdaq-100 name still matches
    // "nasdaq" first and is refused by the third conjunct, so the census's "refused FIRST on this
    // token" convention is unchanged for that whole suite.
    //
    // (#227)'s PIN IS UPDATED, NOT DROPPED — its geared-DAX fund now returns None instead of
    // COUNTRY_TIER. That test going red IS the feature; it exists so this change cannot be silent.
    //
    // REVERT: drop the five tokens and restore `NASDAQ_NOT`. That returns all 56 geared, inverse and
    // overlay funds to the sleeve their name's geography spells, refused on TER alone.
    "covered call", "buffer", "leverage", "daily", "put write",
];

/// (#102) Does an ALREADY-lowercased `n` carry `t` at the START OF A WORD? The tightened matcher
/// behind `hold_name_tokens`, and deliberately word-START rather than whole-word: half of `NARROW`
/// is an intentional prefix ("technolog" must catch Technology AND Technologies), so a whole-word
/// rule would silently un-disqualify the sector funds this list exists to bar. A token that already
/// begins with its own separator (" pab") is a hand-rolled guard for this exact problem and is left
/// to do its job — the boundary is in the token, not around it.
fn token_at_word_start(n: &str, t: &str) -> bool {
    if !t.starts_with(char::is_alphanumeric) {
        return n.contains(t);
    }
    n.match_indices(t).any(|(i, _)| !n[..i].chars().next_back().is_some_and(char::is_alphanumeric))
}

/// Does token `t` fire on the ALREADY-lowercased name `n`? The one place the two matching regimes
/// live: `hold_name_tokens` ON means word-start only, OFF (what ships) means plain substring. It was
/// a closure inside `geo_tier`; (#201) lifted it so the two halves below can be asked separately
/// without either re-spelling the rule (non-negotiable #4).
fn hit(n: &str, t: &str) -> bool {
    if crate::config::hold_name_tokens() { token_at_word_start(n, t) } else { n.contains(t) }
}

/// (#201) WHICH `NARROW` token disqualifies an ALREADY-lowercased name — the fact `geo_tier` computes
/// for every fund in the pond and then throws away, exactly as `hold_miss_reason` threw away the leg
/// index before (#199). Ten rounds have argued about this list without anyone being able to see what
/// it costs; `picks::narrow_census` is the reader that finally prices it.
///
/// Returns the FIRST token in `NARROW` ORDER when several fire, so "MSCI World Small Cap ESG" is
/// reported under "small" and not "esg". The census inherits that convention — its counts are
/// "refused FIRST on this token", never "contains this token".
pub fn narrow_hit(n: &str) -> Option<&'static str> {
    NARROW.iter().copied().find(|t| hit(n, t))
}

/// (#201) The GEO tier an ALREADY-lowercased name matches IGNORING the narrow disqualifier — i.e.
/// "is this name geographically broad at all". `geo_tier` is exactly this AND `narrow_hit` being
/// empty; the census needs the halves apart so it can count the funds that ARE broad by geography and
/// are refused only by a token, which is the supply behind every "should the lane admit factor X".
pub fn geo_hit(n: &str) -> Option<u8> {
    GEO.iter().find(|(t, _)| hit(n, t)).map(|(_, tier)| *tier)
}

/// (#214) WHICH `GEO` token matched — the INDEX FAMILY, not the tier. Runs the SAME
/// first-match-wins scan `geo_hit` runs, so the two can never disagree about what fired
/// (non-negotiable #4: one definition, read two ways, not two definitions).
///
/// A tier answers "which part of the world"; a family answers "which index over it". They are
/// different questions and `hold_core_list` needs both: its cap is documented as existing "so no
/// index family crowds out the others", but the cap counts FUNDS, so when one family owns the two
/// cheapest funds in a sleeve it takes two of the three slots. Live 2026-09-02: the US sleeve
/// printed `s&p 500` once and `msci usa` TWICE out of a supply of 13.
///
/// Takes the RAW name and lowercases it, the way [`hold_breadth_tier`] does — every caller has a
/// `Quote::name` in hand, and a second already-lowercased variant would just be a second way to get
/// this wrong.
pub fn geo_family_of(name: &str) -> Option<&'static str> {
    let n = name.to_lowercase();
    GEO.iter().find(|(t, _)| hit(&n, t)).map(|(t, _)| *t)
}

/// (#217) The family key `(#214)`'s family-first fill should spend a slot on — the FACTOR token for
/// a fund in the factor sleeve, the GEO family for everything else.
///
/// Without this the new sleeve defeats the mechanism built to protect it. Every world-factor fund
/// carries the SAME geo token (`msci world`), so [`geo_family_of`] sees ONE family across all of
/// them and family-first would happily spend all three slots on three quality wrappers — precisely
/// the failure `(#214)` exists to prevent, reintroduced by the sleeve that needs it most.
///
/// The knob is deliberately NOT read here. A factor fund only reaches a caller of this after
/// `hold_suitable` admitted it, and with the sleeve off leg 0 refuses every one of them — so the
/// branch is unreachable when off, and reading the knob would buy nothing but an ungradeable line.
/// `narrow_hit` returns the FIRST token, and [`factor_sleeve_tier`] already guaranteed no other one
/// fires, so for an admitted fund that token IS the factor family.
pub fn sleeve_family_of(name: &str) -> Option<&'static str> {
    let n = name.to_lowercase();
    match narrow_hit(&n) {
        // (#239) …and the Nasdaq-100 token for a fund in the fifth sleeve. WITHOUT THIS ARM THE
        // SLEEVE DEFEATS ITSELF, verbatim the failure (#217) records for factor and (#227) for
        // country: a Nasdaq-100 name carries no GEO token, so `geo_family_of` answers None,
        // `picks::hold_core_list` keys it "?" via its `unwrap_or`, and (#214)'s family-first fill
        // sees ONE nameless family. The knob is deliberately NOT read here, for the reason this
        // function's doc already gives: nothing reaches this line that `hold_suitable` did not admit.
        Some(t) if FACTOR.contains(&t) || SECTOR.contains(&t) || t == NASDAQ_NARROW => Some(t),
        // (#227) …and the COUNTRY token for a single-market fund, which has no GEO token to key on.
        // WITHOUT THIS ARM THE SLEEVE SILENTLY DEFEATS ITSELF: `geo_family_of` answers None for all
        // thirteen admitted funds, `picks::hold_core_list` keys them `"?"` via its `unwrap_or`, and
        // (#214)'s family-first fill sees ONE family across the whole sleeve — so it would spend the
        // rows on the four cheapest DAX wrappers and never reach India or China. That is verbatim
        // the failure (#217) records for the factor sleeve ("the new sleeve defeats the mechanism
        // built to protect it"), and it takes the same one-line fix.
        //
        // Ordered AFTER `geo_family_of`, mirroring the `or_else` in [`geo_tier_at`]: a fund with a
        // geography keeps its geographic family, so no existing key can move.
        _ => geo_family_of(name).or_else(|| COUNTRY.iter().copied().find(|t| hit(&n, t))),
    }
}

/// (#272) …and the SAME question answered by the INDEX instead of the geography word. This is the
/// one spelling of "which family is this fund in", and every caller — `picks::family_key`, and
/// through it `family_first_order`, `picks::retain_new_family_only` and the CORE census — goes
/// through it, so they cannot answer it differently (non-negotiable #4).
///
/// WHY THE GEO TOKEN WAS NEVER THE FAMILY. It is a WORD, and a word is wrong in both directions at
/// once. It SPLITS one index into two families — `msci pacific` and `msci pac ` are the same MSCI
/// Pacific ex Japan, which is how `(#269)` admitted HMXA.L beside the seated CSPXJ.SW and recorded
/// the leak. It also MERGES two indices into one — [`family_first_order`]'s own doc records "FTSE
/// Developed Europe" and "FTSE Developed Europe ex UK" collapsing under a single token. Both
/// directions cost a row, and every cap calibrated on that count under `(#220)` sat on it.
///
/// THE MERGE EXAMPLE IS MEASURED, and the one this round first reached for was WRONG:
/// [`family_first_order`]'s doc cites "FTSE Developed Europe" against "FTSE Developed Europe ex UK",
/// but `GEO` carries `ftse developed europe ex uk` as its own token, so that pair separates today
/// and the doc has rotted. The real pairs, verified against `sleeve_family_of` before this shipped,
/// are `MSCI World` / `MSCI World IMI` (both `msci world`) and `MSCI ACWI` / `MSCI ACWI IMI` (both
/// `acwi`) — an IMI index carries small caps, ~99% of investable market cap against ~85%, so those
/// genuinely are two books wearing one token.
///
/// `Quote::benchmark` is BF's own index name, already captured for `history_proxy`'s twin hints and
/// therefore free here. `(#237)` printed it beside the token as the census's `Yb` column expressly
/// to ask "should this table be a menu of EXPOSURES or of PRODUCTS" WITHOUT shipping an answer; on
/// 2026-09-08 the user took that decision and this is it.
///
/// NO NORMALIZER, AND NONE IS WANTED. `fetch::bf_row_meta` already lowercases and trims it and maps
/// empty to `None`, and BF normalizes the string itself, so same-index funds share the literal —
/// which is why `core::Quote::benchmark`'s own doc says it is never a match key "beyond exact `==`".
/// Exact equality is precisely what a family key needs. If BF ever emits two spellings of one index
/// the key splits a family again, and that is the standing risk this helper carries.
///
/// MISSING BENCHMARK FALLS BACK TO THE TOKEN, so a fund BF has no index name for keys exactly as it
/// does today and cannot be newly separated from its own family by absent data (non-negotiable #5).
/// Coverage was ~84% of the CORE-eligible pond when this shipped, so the lane runs on a MIXED key.
///
/// The knob is a PARAMETER for `(#204)`'s reason, and `(#271)` is the receipt for taking it
/// seriously: threading a knob into the CALLER grades the caller, never the helper above it.
pub fn sleeve_family_at(q: &Quote, by_benchmark: bool) -> Option<&str> {
    if by_benchmark {
        if let Some(b) = q.benchmark.as_deref() {
            return Some(b);
        }
    }
    sleeve_family_of(&q.name)
}

/// (#214) The order to FILL a sleeve in, given each candidate's index family in the sleeve's
/// existing `(domicile, TER, AUM)` order. One pass takes the best fund of each DISTINCT family, in
/// the order those families first appear; everything else follows in its ORIGINAL order.
///
/// `on == false` returns the identity order — today's behaviour byte-for-byte, which is what
/// non-negotiable #1 requires of the knob that feeds this.
///
/// RE-ORDERS, NEVER DROPS, and that is the whole design: the family key is `sleeve_family_at`'s, the
/// benchmark index when the fund names one and else `GEO`'s own token, and that fallback is COARSE.
/// "MSCI World" and "MSCI World IMI" print under ONE `msci world` token though they are different
/// indices, so a hard one-per-family cap would delete a real row
/// to satisfy a key that cannot see the difference. Here every candidate still appears and the cap
/// still fills; only the contested slot changes hands.
///
/// EXACTLY ONE family-first pass, then the original order — load-bearing, and measured. A full
/// round-robin (2nd of each family, then 3rd…) reorders the TAIL by family too, and the 2026-09-02
/// probe caught it doing damage: the US sleeve swapped WEBH.DE (msci usa, 0.03%) out for SP5AU.SW
/// (s&p 500) purely because `s&p 500` appears first, when BOTH families were already on the table.
/// That is a reorder inside a solved problem. Once every family is represented there is nothing
/// left to diversify, so the sleeve's own ranking must resume.
///
/// The knob is a PARAMETER, not a read, for the reason [`ter_cap_for`] and `(#204)` both record —
/// it is a process-wide `OnceLock` no test can flip, so a branch reachable only on an off-default
/// is a branch the mutation gate cannot grade.
///
/// Takes `(tier, family)` per candidate and does its OWN grouping, so the caller stays a
/// three-liner. The alternative — splitting the tier runs at the call site inside `hold_core_list`
/// — was written first and thrown away: it put twelve mutants of index arithmetic and loop bounds
/// into a function the gate can barely reach, several of them killable only by panic or timeout.
/// A stable sort by `(tier, not-first-of-family)` says the same thing with no arithmetic at all:
/// stability IS the "preserve the sleeve's own order" rule, not an implementation detail of it.
pub fn family_first_order(keys: &[(u8, Option<&str>)], on: bool) -> Vec<usize> {
    let mut out: Vec<usize> = (0..keys.len()).collect();
    if !on {
        return out;
    }
    // The key is (tier, family): the SAME token in two sleeves is two families, because the
    // question is "does this sleeve already show that index", and a sleeve is a tier.
    let mut seen: Vec<(u8, &str)> = Vec::new();
    let first: Vec<bool> = keys
        .iter()
        .map(|(t, f)| {
            // a name with no GEO token shares one key: two unspellable names are not two families
            let k = (*t, f.unwrap_or(""));
            let fresh = !seen.contains(&k);
            if fresh {
                seen.push(k);
            }
            fresh
        })
        .collect();
    out.sort_by_key(|&i| (keys[i].0, !first[i]));
    out
}

/// (#202) The `NARROW` tokens the size sleeve rehabilitates — market-cap SEGMENT, nothing else.
/// "value", "quality", "momentum", "equal weight" and the volatility tilts are deliberately absent:
/// they re-weight stocks the lane already owns through MSCI World, which is a tilt, not an exposure.
/// A small-cap fund holds companies no all-world large-cap tracker holds at all.
/// (#240) "russell 2000" joins "small" so the sleeve can RESCUE the index by its name rather than
/// its size word. Both conjuncts of [`size_sleeve_tier`] need it: the first accepts it as the
/// blocking token for RU2K.L (whose name never says "small"), and the second — "no OTHER narrow
/// token fires" — is what keeps R2US.L, a printed CORE row carrying BOTH words, in the sleeve.
const SIZE: [&str; 2] = ["small", "russell 2000"];

/// (#202) The eighth sleeve, ranked last (least diversified). Its own tier because a 0.35% small-cap
/// fund dropped into the developed sleeve loses the cheapest-TER sort to a 0.20% MSCI World tracker
/// and would never be printed — the sleeve is what makes it visible, not the token alone.
/// (#202) …no longer the LAST tier, since (#217) put the factor sleeve after it. Spelled RELATIVE
/// to `FACTOR_TIER` rather than as a literal 8: the two optional sleeves must stay adjacent at the
/// end of the ladder, and a literal here is how a third one would silently overwrite this one.
pub const SIZE_TIER: u8 = FACTOR_TIER - 1;

/// (#217) The `NARROW` tokens the FACTOR sleeve rehabilitates. Deliberately three, and deliberately
/// not five: "momentum" is a high-turnover bet that contradicts a 20-year hold, and "min vol"/
/// "minimum vol" target VOLATILITY rather than return, so neither belongs in a table whose header
/// says buy-and-hold. Chosen by the user; the omission is a scope decision, not a measurement.
///
/// THIS OVERRIDES A SHIPPED PRINCIPLE, BY DECISION AND NOT BY EVIDENCE. `(#210)`'s receipt states
/// that small caps are "a different slice of the market, not a re-weighting of names MSCI World
/// already holds, which is why value/quality/momentum are deliberately NOT in `core::SIZE`". That
/// was never priced. It has now been overridden on purpose — see the `(#217)` receipt in
/// tests/ci-settings.yaml, which records both halves so a future round can revert on the principle
/// alone without re-running anything.
///
/// (#228) AMENDED — "momentum" SHIPS; "min vol"/"minimum vol" STILL DO NOT. The paragraph above
/// recorded a single scope decision covering both, and only HALF of it was overturned, on its own
/// stated reasoning. Momentum was excluded as "a high-turnover bet that contradicts a 20-year hold",
/// but that turnover is the FUND's internal rebalancing, which a holder of the wrapper never pays —
/// they buy the ETF once and hold it, and the index does the trading. The volatility half stands
/// unchallenged and is deliberately NOT re-opened: a min-vol fund targets variance at the expense of
/// return, which is the opposite of what this table is asked for.
///
/// THE MIN-VOL EXCLUSION IS LIVE AND COSTLY, NOT VACUOUS, and is recorded that way so nobody
/// "completes" the set believing it is free: the 2026-09-03 census found XDEB.DE (Xtrackers MSCI
/// World Minimum Volatility, EUR 1.1B, 0.25%, Acc, Full, IE) CLEARING EVERY LEG. It is refused by
/// this array alone. `factor_sleeve_admits_minimum_vol_but_not_its_alias` pins it (renamed by
/// (#236), which overturned the half this sentence records).
///
/// (#236) AMENDED — "minimum vol" SHIPS. The paragraph above is left standing because it is the
/// honest record of what was overturned, and it was overturned BY DECISION, NOT BY EVIDENCE: the
/// user asked for the two tilt sleeves to be fed and named min-vol as in scope. NOTHING MEASURED
/// HERE REFUTES (#228) — its argument was that a fund targeting variance at the expense of return is
/// the opposite of this table's ask, and that argument is untouched. What was measured is only the
/// PRICE, and (#228) had already priced it: the 2026-09-04 census re-confirmed XDEB.DE clearing
/// every leg, so the token admits a real fund and `(#215)`'s "a token that admits nothing is
/// speculation" is satisfied. A future round can revert on the (#228) principle alone, with no
/// measurement, exactly as (#217) and (#218) each recorded for their own overrides.
///
/// "min vol" IS DELIBERATELY NOT HERE, and not by oversight — the two spellings are NOT
/// interchangeable. It is a distinct `NARROW` token, so [`sleeve_family_of`] would key it as a
/// SEPARATE FAMILY from "minimum vol" while naming the SAME exposure: a cap of 6 for 5 real tilts,
/// which is precisely the inflation `(#220)`'s family-count rule exists to stop. It also admits
/// nothing today — the census found no fund spelling it that clears a leg — so `(#215)` refuses it
/// on its own terms as well. Ship it only WITH a named fund in the receipt AND a family collapse
/// for the alias; adding the token alone would silently license a row.
const FACTOR: [&str; 5] = ["quality", "value", "equal weight", "momentum", "minimum vol"];

/// (#217) The tenth sleeve, ranked last. Its own tier for the reason `SIZE_TIER` has one: a factor
/// fund dropped into the developed sleeve loses the cheapest-TER sort to a 0.20% MSCI World tracker
/// and would never print. UNLIKE the size sleeve it carries NO TER ceiling of its own — [`ter_cap_for`]
/// is deliberately untouched — because the live pond has FOUR funds clearing the BASE 0.25% cap,
/// one per factor family. There is no cap here to walk upward, which is the hazard `(#202)`/`(#210)`
/// each had to pre-register against.
///
/// (#228) THE COUNT MOVED THREE -> FOUR AND THE CEILING STILL DID NOT. This round pre-registered a
/// `hold_factor_sleeve_ter` before its census, on the theory that momentum might need one, and the
/// census refused it the honest way: XDEM.SW (Xtrackers MSCI World Momentum, EUR 1.9B, Acc, Full,
/// IE) clears at 0.25% like the other three. So NO ceiling ships, and `(#217)`'s pre-registration
/// against a factor ceiling stands INTACT rather than overridden. The sentence above is still true
/// on its own terms, which is the point — it was never a claim about how many tokens FACTOR holds.
/// (#218) …no longer the LAST tier either, since the sector sleeve went after it. Spelled RELATIVE
/// to `SECTOR_TIER` for the reason `SIZE_TIER` is spelled relative to this one: the optional sleeves
/// must stay adjacent at the end of the ladder, and a literal is how the next one silently
/// overwrites its neighbour.
pub const FACTOR_TIER: u8 = SECTOR_TIER - 1;

/// (#217) Which geographies earn the factor sleeve — tier 0 and 1 ONLY. This carried `(#210)`'s
/// reasoning for the size sleeve verbatim: the sleeve is labelled `world factor`, and a EUROPE
/// quality fund in it is two bets (region × factor) wearing the name of one, when the lane already
/// carries a Europe sleeve for the region half. The live pond holds 53 regional factor funds against
/// 13 world ones, so an unrestricted sleeve would fill on the wrong axis.
///
/// (#229) reversed that reasoning for SIZE and deliberately did NOT reverse it here, so this array
/// now stands on its own. The reason is `sleeve_family_of`, and it is asymmetric: a FACTOR fund keys
/// on its TOKEN, so a US quality fund shares the family `"quality"` with the world one and widening
/// buys SUPPLY but no FAMILY. Since the sleeve fills cheapest-first per family, XDEW.L (S&P 500
/// Equal Weight, 0.15%) would DISPLACE MWEP.L (0.20%) — removals, not additions, and absorbing them
/// with a cap raise is the argmax `(#220)` forbids. A SIZE fund falls THROUGH to `geo_family_of`
/// instead (pinned: world small-cap keys `"msci world"`), so a regional one keys a NEW family and
/// the same widening is purely additive there. Do not re-propose this one on the size precedent.
const FACTOR_GEO: [u8; 2] = [0, 1];

/// (#218) The `NARROW` tokens the SECTOR sleeve rehabilitates — a GICS-style slice of the market.
/// "nasdaq" is deliberately absent: the Nasdaq-100 is a broad growth index, not a sector, and
/// admitting it here would file it under a label that misdescribes it.
///
/// THIS OVERRIDES THE SAME SHIPPED PRINCIPLE `(#217)` DID, AND HARDER — BY DECISION, NOT EVIDENCE.
/// `(#210)` reserves the CORE for broad market exposure; `(#217)` overrode that for factor tilts,
/// which at least re-weight a universe the lane already owns. A sector fund does not: it is a
/// CONCENTRATED BET inside a table whose header says diversified. Chosen by the user with that
/// stated. See the `(#218)` receipt in tests/ci-settings.yaml, which records both halves so a future
/// round can revert on the principle alone without re-running anything.
/// (#222) …completed to the GICS eleven. The three tokens exist for the reason the `(#222)` note in
/// [`NARROW`] gives; they are HERE for symmetry, which is the whole argument — the sleeve already
/// admits eight GICS sectors, and refusing Utilities while admitting Industrials states no principle
/// anyone could revert on. ADMITS NOTHING TODAY: all five funds it reaches sit under the EUR 1B AUM
/// floor, so this is (#216)'s "inert today, deliberately fixed anyway" and the floor is the mask.
/// REVERT: drop the three from HERE alone. That refuses them the sector sleeve while [`NARROW`] goes
/// on keeping them out of the geographic ones — i.e. the (#200) behaviour, not the pre-(#222) one.
const SECTOR: [&str; 18] = [
    "technolog", "information", "info tech", "financ", "semiconduct",
    "health", "energy", "industrial", "communicat", "biotech",
    "utilit", "material", "consumer",
    // (#276) the five supersector names, kept in step with [`NARROW`] so a WORLD or US fund in one
    // of these families can still reach the sector sleeve rather than being refused outright. The
    // EUROPE ones stay out regardless, because tier 5 is not in [`SECTOR_GEO`] — that is the policy
    // pinned at the region x sector block below, and (#236) ARM 2 refused widening it. NOT a
    // loosening: without this line these five would be the only sector families with no sleeve.
    "banks", "insur", "basic resource", "automobil", "real estate",
];

/// (#218) Tokens that may CO-OCCUR with a sector one without disqualifying the fund, but that never
/// NAME a family. Load-bearing, and measured: the live probe found `sector` firing on FOUR of the
/// nine admissible funds — "iShares S&P 500 Information Technology **Sector**" reads
/// `[technolog+information+sector]` — so `(#217)`'s third conjunct copied verbatim would have
/// refused the sleeve's single largest fund (IITU.L, EUR 15.6B). It is NOT in [`SECTOR`] because a
/// fund whose FIRST token is the bare word "sector" has not named a sector, and must still be
/// refused; keeping the two lists apart is what makes that fall out for free.
///
/// "select" is deliberately NOT here. The S&P *Select Sector* suite exists, but every one of its EU
/// listings (XLKS.L and friends) carries no `GEO` token at all and is refused a step earlier — so
/// admitting the word would buy nothing today, and the 34 geo-broad funds refused FIRST on "select"
/// are by construction not sector funds, or a sector token would have matched ahead of it.
const SECTOR_OK: [&str; 1] = ["sector"];

/// (#218) The eleventh sleeve, ranked LAST — least diversified of all, which is exactly where a
/// concentrated bet belongs in a ladder ordered broadest-first. Its own tier for the reason
/// `SIZE_TIER` and `FACTOR_TIER` each have one: a 0.25% sector fund dropped into the developed
/// sleeve loses the cheapest-TER sort to a 0.06% MSCI World tracker and would never print.
///
/// NO TER ceiling of its own — [`ter_cap_for`] is deliberately untouched, as it was for `(#217)`.
/// The live probe found nine funds clearing the BASE 0.25% cap across five families, so there is
/// nothing here to walk upward. The `(#218)` receipt pre-registers against adding one.
pub const SECTOR_TIER: u8 = COUNTRY_TIER - 1;

/// (#218) Which geographies earn the sector sleeve. WIDER than [`FACTOR_GEO`] by one tier, and the
/// widening is the whole reason this constant is not simply reused: `geo_hit` answers `None` for
/// most sector funds in the pond (VanEck Semiconductor, iShares MSCI Global Semiconductors and
/// Invesco Technology S&P US Select Sector match no `GEO` token at all), so `[0, 1]` would have
/// admitted almost nothing. Tier 3 is the S&P 500 sector suite, which is the canonical instrument
/// set for this exposure and supplies four of the nine admissible funds — including the largest.
///
/// What it still REFUSES is the point: a fund must name a broad index to enter, so the invariant
/// every CORE row has held since the lane existed survives — each row is a geographically
/// identified fund, never a bare theme.
const SECTOR_GEO: [u8; 3] = [0, 1, 3];

/// (#218) The same four conjuncts as [`factor_sleeve_tier`], on the sector tokens, with the third
/// one widened by [`SECTOR_OK`] — see that constant for why a verbatim copy refuses IITU.L. The
/// conjunct still does the work it does in the other two sleeves: it is what keeps the ESG-crossed
/// funds out (the live pond holds "Fineco AM MSCI World Financials Sustainable Select" and
/// "…Information Technology Sustainable", both refused on `sustainab`) and the currency-hedged ones
/// (IUHE.AS, refused on `hedged`).
fn sector_sleeve_tier(n: &str, first: &str, on: bool) -> Option<u8> {
    if !on || !SECTOR.contains(&first) {
        return None;
    }
    if NARROW.iter().any(|t| !SECTOR.contains(t) && !SECTOR_OK.contains(t) && hit(n, t)) {
        return None;
    }
    SECTOR_GEO.contains(&geo_hit(n)?).then_some(SECTOR_TIER)
}

/// (#227) Which single markets earn a row of their own. MEASURED, never guessed: a live census of
/// the 1549 geo-less, tilt-less EU-buyable ETFs priced 27 candidate spellings against every
/// admission leg, and these are the SEVEN that reach a fund clearing all five. The twenty that
/// reached none — `cac 40`, `nifty`, `taiwan`, `brazil`, `mexico`, `canada`, `australia`, `asx`,
/// `switzerland`, `saudi`, `netherlands`, `italy`, `spain`, `poland`, `turkey`, `indonesia`,
/// `vietnam`, `south africa` among them — are deliberately NOT here: `(#215)`/`(#222)` settled that
/// a token which admits nothing is speculation carrying a maintenance cost.
///
/// NEVER add a bare `uk` token. "FTSE Developed Europe ex UK" contains it, and 11 funds in the live
/// pond carry an `ex uk`/`ex-uk` spelling — the token would hijack them out of the Europe sleeve
/// into this one. `ftse 100` is the safe spelling and is what the census measured.
const COUNTRY: [&str; 13] = [
    "dax",
    "euro stoxx 50",
    "msci emu",
    // (#281) …and the two OTHER spellings of the same currency bloc, which `msci emu` cannot reach:
    // "Vanguard FTSE Eurozone" (VEXA.DE, EUR 0.6B, 0.07%) and "Amundi Prime Eurozone". They belong
    // HERE and not in the tier-5 Europe sleeve, because the eurozone is the bloc `msci emu` already
    // names — filing a synonym one sleeve away would print one exposure twice under two labels,
    // which is the thing `SECTOR_GEO`'s own policy note calls "two bets wearing the name of one",
    // and it would break non-negotiable #4 besides.
    //
    // SPELLED SPECIFICALLY, NOT AS A BARE `eurozone`, AND THE BARE WORD IS MEASURED-REFUSED. 56 pond
    // names carry it and 10 survive NARROW, but six of those ten are not broad equity at all:
    // "BNP Paribas Easy FTSE EPRA/NAREIT Eurozone Capped" (x2) is a REIT fund, "Deka Eurozone
    // Rendite Plus 1-10" is a bond fund, "First Trust Eurozone AlphaDEX" (x2) is a factor strategy
    // and "WisdomTree Eurozone Efficient Core" is equity plus treasury futures. NARROW cannot spell
    // any of them, and nothing downstream in this lane re-checks that a fund is equity — which is
    // why bonds and gold show up in the (#203) blind spot in the first place. A bare token would
    // walk all six into a geographic sleeve. This is (#227)'s bare-`uk` rule on a new word.
    "ftse eurozone",
    "prime eurozone",
    "ftse 100",
    "korea",
    // (#282) TAIWAN, WHICH (#227) MEASURED AS REACHING NOTHING AND THE POND HAS SINCE CHANGED. It
    // is named in that round's list of spellings that "reached none", and the census that produced
    // the list ran against a pond which refused every synthetic fund. (#234) re-measured eleven of
    // those spellings on the post-(#233) pond and found two had started clearing — `cac 40` and
    // `" spi "` — and shipped them on exactly that evidence. Taiwan was not among the eleven it
    // re-probed. It clears now: FLXT.L, "Franklin FTSE Taiwan UCITS ETF", EUR 1.0B at 0.19%, in
    // this round's GEO blind spot having passed every other leg.
    //
    // IT IS THE ONLY GENUINELY ABSENT COUNTRY LEFT IN THE CENSUS. Taiwan is roughly 2% of ACWI and
    // the table held no Taiwanese exposure at all, so unlike a second spelling of a seated market
    // this token buys a market rather than a wrapper.
    //
    // THE BARE WORD IS SAFE HERE, and that is measured rather than assumed — the audit (#281) made
    // mandatory. Ten pond names carry "taiwan" and every one of them is equity, so the
    // bond-fund trap that refused a bare `eurozone` does not exist for this word. Four are
    // leveraged or inverse ETPs ("Leverage Shares 3x Long Taiwan" and kin) and NARROW already
    // spells `leverage` and `daily`, so they die before any sleeve sees them. Of the rest only
    // FLXT.L clears: the iShares fund is Dist, and the HSBC and Xtrackers funds fail a later leg.
    "taiwan",
    "india",
    "china",
    // (#234) BOTH REACHABLE ONLY SINCE (#233). (#227) priced 27 candidate spellings against a pond
    // that refused every synthetic fund and recorded twenty as reaching none; swap admission moved
    // two of them. Re-measured 2026-09-04 on the post-(#233) pond, same throwaway probe over
    // `hold_miss_but_breadth` (non-negotiable #4, no leg re-spelled), `allow_swap = true`:
    //   cac 40    8 funds named ->  1 clears   (CACC.PA EUR 4.5B 0.25%)
    //   " spi "   4 funds named ->  1 clears   (SPIA.SW EUR 2.4B 0.09%)
    // Every other one of (#227)'s twenty still reaches nothing and stays unspelled, and so do the
    // eleven further spellings this round probed (smi, ftse mib, ibex, omx, tsx, nikkei, hang seng,
    // sensex, bovespa, spi etf, core spi) — a token that admits nothing is speculation with a
    // maintenance cost.
    "cac 40",
    // (#283) SWITZERLAND IS NOW SPELLED TWICE, AND (#272) IS WHY. (#234) declined `switzerland` on
    // three legs and (#282) re-checked and kept the refusal. THE LOAD-BEARING LEG HAS SINCE ROTTED:
    // it read "`sleeve_family_of` keys a family off the matched token, so shipping both would print
    // two Swiss rows and defeat the very mechanism (#197)/(#220) built the family count on". (#272)
    // REPLACED THAT KEY WITH THE BENCHMARK INDEX, and did it precisely to stop one token standing
    // for two universes. Under today's key SPI and MSCI Switzerland 20/35 are two families, and two
    // families printing two rows is the DESIGN and not the defect — (#243) seats three Japanese
    // universes on that argument, (#282) seats FTSE and MSCI North America on it and pins them apart
    // with an `assert_ne!`. This was the LAST place the pre-(#272) mechanism was still quoted.
    //
    // THE OTHER TWO LEGS SURVIVE AND ARE NOT REFUSALS. SPI is the whole Swiss market at 0.09%
    // against a capped 20/35 subset at 0.20%; both true, and both are arguments about which fund
    // RANKS FIRST rather than about whether the second may appear at all. The sort settles rank on
    // its own — SPIA.SW is cheaper, keeps its slot, and the new family takes an ADDITIONAL one.
    // Nothing is traded away, which is the test (#213) sets and the test (#281) failed `ac world`
    // on. The AUM leg rotted earlier and (#282) recorded it: EUR 2.6B where (#234) read 0.0B.
    //
    // THE BARE WORD IS SAFE, MEASURED rather than assumed — the audit (#281) made mandatory.
    // Fifteen pond names carry "switzerland" and EVERY ONE IS EQUITY, so the bond-fund trap that
    // refused a bare `eurozone` does not exist for this word. None of the fifteen carries a GEO
    // token either, so it cannot hijack a seated row out of another sleeve. Exactly one clears every
    // leg: SW2CHB.SW, "UBS MSCI Switzerland 20/35 UCITS ETF CHF acc", EUR 2.64B at 0.20%, and at
    // 12.9 years it is the LONGER-RUNNING share class of the two Swiss rows (SPIA.SW reads 1.5).
    //
    // THE OTHER FOURTEEN DIE ON LEGS THAT ALREADY EXIST, and the live funnel accounts for every one
    // of them: SIX on NARROW (one `esg`, two `socially responsible`, two `hgbp`, one `husd`), so
    // "not broad-index" falls by exactly NINE — of which TWO are the Xtrackers funds at 0.30%
    // against the 0.25% cap (TER 178 -> 180), FIVE are Dist or Ukdis (not Acc 188 -> 193), ONE is
    // Amundi's accumulating MSCI Switzerland below the AUM floor (124 -> 125), and ONE is SW2CHB.SW
    // (QUALIFIED 150 -> 151). 2 + 5 + 1 + 1 = 9, with no unexplained residue.
    //
    // RE-MEASURED BESIDE IT, the nine spellings (#234) listed as reaching nothing STILL REACH
    // NOTHING: smi 9 named, ftse mib 8, ibex 3, omx 4, nikkei 11, hang seng 1, tsx/sensex/bovespa 0
    // — ZERO clears each. (#215) governs and they stay unspelled. Only `switzerland` moved.
    //
    // DISJOINT FROM `" spi "`: no pond name contains both, so first-match order between the two is
    // free and this sits here for readability rather than for precedence.
    "switzerland",
    //
    // DELIMITED ON BOTH SIDES for the reason "msci em ", "msci pac " and "sri " are, and the reason
    // this sleeve's own receipt gives for NEVER ADDING A BARE `uk` TOKEN: `hold_name_tokens` ships
    // OFF, so the match is a bare `contains` and a naked "spi" would swallow any name carrying those
    // three letters mid-word. Pinned in `pure_logic`.
    " spi ",
];

/// (#227) The twelfth sleeve, ranked LAST — a single market is the least diversified thing the lane
/// admits, and the ladder is ordered broadest-first. Appended at the bottom the way `(#217)` and
/// `(#218)` each appended theirs, which is also why `SIZE_TIER`/`FACTOR_TIER`/`SECTOR_TIER` keep
/// their shipped literals 8/9/10: only this constant and `HOLD_TIERS` moved.
///
/// NO TER ceiling of its own — [`ter_cap_for`] is deliberately untouched, the stance `(#217)` took
/// for factor and `(#218)` for sector. All thirteen funds the census admits price at 0.09%-0.20%
/// against the BASE 0.25% cap, so there is nothing here to walk upward.
pub const COUNTRY_TIER: u8 = NASDAQ_TIER - 1;

/// (#239) The THIRTEENTH sleeve, ranked LAST, and the reason [`COUNTRY_TIER`] above is now anchored
/// to THIS constant rather than to `HOLD_TIERS` directly: the ladder gained a rung at the bottom, and
/// re-anchoring is what keeps tiers 0-11 on the numbers they shipped. Nothing already printed moves,
/// so every tier pin in this file stays true and the golden fixtures cannot shift.
///
/// WHY A SLEEVE AND NOT A `GEO` TOKEN, which is the whole argument: `(#234)` pre-registered a US cap
/// raise 4->5 and then REFUSED it, because the fifth family was `russell 1000` carrying only iShares
/// Russell 1000 GROWTH — and [`geo_tier`]'s rule is GEOGRAPHY, NEVER INDUSTRY OR STYLE. A
/// financials-free top-100-by-cap on one exchange meets that same objection exactly, so the
/// Nasdaq-100 must NOT go in `GEO` and `hold_per_tier_us` must NOT move. It goes where every other
/// non-geographic class the lane admits went: its own sleeve, claimed back out of `NARROW` by
/// [`geo_tier_at`]'s branch, the fifth use of the hatch `(#202)`, `(#217)`, `(#218)` and `(#227)`
/// each used before it. A separate LABEL is also the honest one — the row is a concentration bet,
/// and printing it beside CRSP US Total Market would say it is a US market tracker.
///
/// NO TER ceiling of its own — [`ter_cap_for`] untouched, the stance `(#217)`, `(#218)` and `(#227)`
/// all took. Every fund the census admits prices at 0.20%-0.23% against the BASE 0.25% cap, so there
/// is nothing here to walk upward, and `hold_max_ter` DOES NOT MOVE: the four funds sitting at
/// 0.30%-0.33% (CSNDX.SW, EQAC.SW, PUST.PA, EXXT.DE) STAY OUT, which is the trade the `hold_factor_sleeve` note in
/// ci-settings (NO TER CEILING, DELIBERATELY) already refused once for a sleeve whose funds sat five basis points over.
pub const NASDAQ_TIER: u8 = HOLD_TIERS as u8 - 1;

/// (#227) STRUCTURALLY THE INVERSE of the other three optional sleeves, and that is the whole trick.
/// [`size_sleeve_tier`], [`factor_sleeve_tier`] and [`sector_sleeve_tier`] all fire from INSIDE
/// [`geo_tier_at`]'s `narrow_hit` branch, on a fund that HAS a geography and carries one tilt word.
/// This one fires on the fall-through, on a fund that has NEITHER — which is exactly the population
/// `picks::geo_miss_census` was built to name.
///
/// So it needs no NARROW conjunct of its own, unlike all three of its siblings: a name carrying any
/// narrow token never reaches this line. Bond, hedged, ESG, screened, SRI and covered-call country
/// funds are therefore refused for free, by machinery that already existed. The census proves the
/// leveraged ones are too — 3DEL.L (DAX 3x Daily Leveraged) and DSD.PA (ShortDAX -2x) both die on
/// the TER leg at 0.75% and 0.60%, and not one of the thirteen admitted funds is geared.
///
/// `cap` is the row cap, doubling as the on/off knob at 0 — the shape [`ter_cap_for`]'s doc records
/// and `hold_size_sleeve_ter` already ships, one number instead of a bool plus a number. Passed, not
/// read, for the reason that doc gives: the knob is a process-wide `OnceLock` no test can flip, so a
/// branch firing only when the sleeve is open would be one the mutation gate cannot reach.
pub(crate) fn country_sleeve_tier(n: &str, cap: usize) -> Option<u8> {
    (cap > 0 && COUNTRY.iter().any(|t| hit(n, t))).then_some(COUNTRY_TIER)
}

/// (#251) The one phrase that reaches a developed-world tracker naming no index at all.
///
/// `GEO` keys on INDEX names, and that is why `L&G Global Equity UCITS ETF` (LGGL.L, EUR 1.5B,
/// 0.10%, full replication, IE) sat in the `GEO blind spot`: it tracks the Solactive Core Developed
/// Markets Large & Mid Cap index and says so nowhere in its name. `GEO`'s own doc parked it as
/// "tier 0 or 1 unresolved" because the answer could not be verified offline; the index resolves it
/// to DEVELOPED, so tier 1.
///
/// Why a scoped token and not a `GEO` entry: `GEO`'s doc warns that "a generic `global` token would
/// admit bonds", and the blind spot holds `iShares Global Aggregate Bond` as live proof. Two things
/// answer that. The phrase carries `equity`, which no bond, gold, cash or commodity fund in that
/// census carries; and this arm runs on the FALL-THROUGH, after `geo_hit`, so any fund with a real
/// geography token keeps the sleeve it already had. That ordering IS the zero-removals proof — the
/// argument `(#227)` made for the country sleeve, needing no reasoning about `GEO`'s order.
const DEVELOPED_EQUITY: &str = "global equity";

/// (#251) …and the two things that phrase catches which this lane refuses everywhere. SCOPED TO THIS
/// ARM rather than appended to `NARROW`, the stance `(#239)` took for `NASDAQ_NOT` and for the same
/// reason: a global append can move a placement some other sleeve already ships. Both are live names
/// off the same census:
///
///   SAHE.DE  EUR 1.1B  0.25%  Schroder Global Equity ACTIVE UCITS ETF   -> "active"
///   3DGH.L        n/a    n/a  Robeco 3D Global Equity UCITS ETF GBP(H)  -> "(h)"
///
/// `3DGH.L` is the one that matters. Its TER and AUM are BOTH unknown, and `hold_allow_unknown_ter`
/// (#240) plus the AUM leg's missing-data pass (non-negotiable #5) mean nothing downstream refuses
/// it — this list is the only thing between a GBP-hedged share class and the CORE table.
const DEVELOPED_EQUITY_NOT: [&str; 2] = ["active", "(h)"];

/// (#251) Does an ALREADY-lowercased name earn the developed sleeve on [`DEVELOPED_EQUITY`]? Three
/// conjuncts, all load-bearing: the cap must be OPEN (0 = the arm is inert and the lane is
/// byte-identical, non-negotiable #1), the phrase must appear, and no guard token may fire.
///
/// The cap gates the TOKEN and not merely the row count, and that coupling is the design. At the
/// shared cap of 3 this token would EVICT rather than add: `hold_family_first` takes the best fund of
/// each distinct family in rank order, so a fourth family against three slots drops the last one —
/// VHVE.L, the sole fund of the `ftse developed` family. Losing an exposure is what `(#213)`'s
/// family-for-family standard refuses, so the phrase is reachable only where a slot exists for it.
pub(crate) fn developed_equity_tier(n: &str, cap: usize) -> Option<u8> {
    (cap > 0 && n.contains(DEVELOPED_EQUITY) && !DEVELOPED_EQUITY_NOT.iter().any(|t| n.contains(t)))
        .then_some(1)
}

/// (#202) Does an ALREADY-lowercased name earn the size sleeve, given the FIRST narrow token that
/// fired on it? All four conjuncts are load-bearing: the knob must be on (0.0 = off, and no fund
/// clears a 0.0% cap anyway), the blocking token must be a market-cap one, NO OTHER narrow token may
/// fire ("MSCI World Small Cap ESG" is still an ESG fund), and the name must carry SOME geography —
/// a bare "Global X Small Cap" names no index universe at all and is refused for that.
///
/// (#229) REVERSES `(#210)`'s restriction of that last conjunct to tiers 0 and 1, BY DECISION and
/// not by new evidence — the user asked for every region. `(#210)` rested on two grounds and both
/// are spent: the "world small-cap" LABEL was ours to change (and `picks::SLEEVE[8]` now reads
/// "small-cap"), and "region × size is two bets under the name of one" was already overridden for
/// the neighbouring sleeve when `(#218)` widened `SECTOR_GEO` to `[0, 1, 3]` on a supply argument.
/// The `SIZE_GEO` array is GONE rather than listing 0..=7: a constant that admits every value
/// `geo_hit` can return is not a filter.
///
/// The census that priced this (live `screen`, 4594-EU-buyable-ETF pond, 2026-09-03) found 62
/// small-cap ETFs, of which 24 die on a second narrow token and 22 carry no GEO token at all. Of the
/// 16 that reach the legs, exactly TWO clear all of them at the shipped 0.35% ceiling: WSML.L
/// (tier 1, `msci world`, already shipped) and XXSC.DE (tier 5, `msci europe`, €3.0B, 0.30%, Acc) —
/// the single fund `(#202)`'s geography-agnostic probe admitted and `(#210)` evicted. So this
/// reversal is worth exactly one row, and it is the row `(#210)` named.
fn size_sleeve_tier(n: &str, first: &str, cap: f64) -> Option<u8> {
    if cap <= 0.0 || !SIZE.contains(&first) {
        return None;
    }
    if NARROW.iter().any(|t| !SIZE.contains(t) && hit(n, t)) {
        return None;
    }
    geo_hit(n).map(|_| SIZE_TIER)
}

/// (#217) The same four conjuncts as [`size_sleeve_tier`], on the factor tokens: the knob must be
/// on, the blocking token must be a FACTOR one, NO OTHER narrow token may fire, and the geography
/// must be a world one. The third conjunct is the load-bearing one HERE in a way it is not for
/// size — the live pond holds 55 factor funds that are ALSO ESG/screened/sustainable against 13 that
/// are clean, so without it the sleeve would fill four-to-one with funds carrying a values overlay
/// nobody asked for. `on` is a plain bool, not a TER cap, because this sleeve has no ceiling of its
/// own; see [`FACTOR_TIER`].
fn factor_sleeve_tier(n: &str, first: &str, on: bool) -> Option<u8> {
    if !on || !FACTOR.contains(&first) {
        return None;
    }
    if NARROW.iter().any(|t| !FACTOR.contains(t) && hit(n, t)) {
        return None;
    }
    FACTOR_GEO.contains(&geo_hit(n)?).then_some(FACTOR_TIER)
}

/// (#239) The `NARROW` token this sleeve claims back, spelled ONCE and read by both
/// [`nasdaq_sleeve_tier`] and [`sleeve_family_of`] — non-negotiable #4, so the sleeve and the family
/// key it produces cannot drift apart the way two literals would.
const NASDAQ_NARROW: &str = "nasdaq";

/// (#239) …and the PRECISION filter over it. `NARROW`'s `nasdaq` is deliberately broad — it refuses
/// the whole exchange's index suite — and this is the one member of that suite which is a broad US
/// large-cap holding rather than a bet on an industry. Both spellings are live in the pond: iShares
/// and Xtrackers write "NASDAQ 100", Invesco and Amundi write "NASDAQ-100".
///
/// It is what refuses the near-misses the bare token would wave through, MEASURED on the same
/// 4568-ETF pond: "Invesco NASDAQ Next Generation 100" (the 101st-200th companies, a different
/// index), "First Trust Nasdaq Cybersecurity", "NASDAQ Global Climate Tech" and "Nasdaq Clean Edge
/// Smart Grid" — thematics that merely license the exchange's name.
const NASDAQ: [&str; 2] = ["nasdaq 100", "nasdaq-100"];

/// (#239) The FIFTH sleeve-rescue arm, structurally identical to [`size_sleeve_tier`]: a fund whose
/// FIRST narrow token is this sleeve's, carrying no OTHER narrow token, is claimed back out of leg 0.
///
/// `cap` doubles as the on/off knob at 0 — [`ter_cap_for`]'s documented shape and the one
/// `hold_size_sleeve_ter` and `hold_per_tier_country` already ship, one number instead of a bool plus
/// a number, so the whole sleeve costs exactly ONE config field. PASSED, NOT READ, per `(#204)`: the
/// knob is a process-wide `OnceLock` no test can flip, so a branch firing only with the sleeve open
/// is one the mutation gate cannot reach.
///
/// THE THIRD CONJUNCT IS WHAT MAKES IT SAFE, and the census shows it earning its place: of 66
/// EU-buyable ETFs whose first narrow token is `nasdaq`, it refuses NESG.L and N1EU.DE on `esg`,
/// IEWQ.SW on `equal weight`, NDXH.PA and NSDCH.SW on `hedged`, ANAE.MI on ` h acc`, and BCFM.DE on
/// `esg` again. Exactly FIVE clear every leg, all five plain index trackers.
fn nasdaq_sleeve_tier(n: &str, first: &str, cap: usize) -> Option<u8> {
    if cap == 0 || first != NASDAQ_NARROW {
        return None;
    }
    if !NASDAQ.iter().any(|t| hit(n, t)) {
        return None;
    }
    if NARROW.iter().any(|t| *t != NASDAQ_NARROW && hit(n, t)) {
        return None;
    }
    Some(NASDAQ_TIER)
}

/// (#202) Does the census line print this sleeve? An optional sleeve is HIDDEN while its knob is
/// off, so a lane with both off prints byte-identically to its eight-sleeve self — non-negotiable #1.
/// Every GEOGRAPHIC sleeve always prints, empty or not: round 118's rule, because an absent sleeve
/// and one the pond cannot fill are different facts and the reader needs to tell them apart.
///
/// (#217) Was `sleeves_shown`, a COUNT consumed by `.take(n)`. A count cannot express TWO
/// INDEPENDENTLY optional sleeves — size OFF with factor ON is a live combination and would have
/// printed the factor cell under the size cell's LABEL, silently. The predicate is the same rule
/// stated per-tier, and it is what makes the two knobs orthogonal instead of ordered.
pub fn sleeve_visible(
    tier: usize,
    size_cap: f64,
    factor_on: bool,
    sector_on: bool,
    country_cap: usize,
    nasdaq_cap: usize,
) -> bool {
    match tier as u8 {
        SIZE_TIER => size_cap > 0.0,
        FACTOR_TIER => factor_on,
        SECTOR_TIER => sector_on,
        // (#227) the fourth optional sleeve, hidden on the same rule as the other three — a lane
        // with all four off prints byte-identically to its eight-sleeve self (non-negotiable #1).
        COUNTRY_TIER => country_cap > 0,
        // (#239) the fifth optional sleeve, hidden on the same rule as the other four.
        NASDAQ_TIER => nasdaq_cap > 0,
        _ => true,
    }
}

/// (#207) How many rows a sleeve may print. Tier 0 (all-world) can carry its own ceiling because it
/// is the only sleeve where an extra row is a DIFFERENT product rather than another wrapper of what
/// is already shown: ACWI, ACWI IMI and FTSE All-World track different universes, and (#207) admitted
/// two funds into a sleeve that was already saturated at 3. `all_world` 0 = no override, inherit
/// `base` — which is today's behaviour exactly, on every tier.
///
/// Both caps are parameters rather than reads, for the reason [`ter_cap_for`] records: the knobs are
/// process-wide `OnceLock`s no test can flip, so a branch that only fires on an off-default would be
/// a branch the mutation gate cannot reach.
/// (#220) …and the SECTOR sleeve can carry its own for the opposite reason: it is the one sleeve
/// where the shared cap hides a whole FAMILY rather than a wrapper. (#197) set that cap at 3 on the
/// finding that every sleeve prints at least as many rows as it has index families; (#218) built the
/// first sleeve that holds five. `sector` 0 = no override, inherit `base`, today's behaviour exactly.
pub fn tier_cap(
    tier: usize,
    base: usize,
    all_world: usize,
    developed: usize,
    us: usize,
    europe: usize,
    size: usize,
    factor: usize,
    sector: usize,
    country: usize,
    nasdaq: usize,
) -> usize {
    if tier == 0 && all_world > 0 {
        all_world
    } else if tier == 1 && developed > 0 {
        // (#251) …and the developed sleeve carries its own, next in ladder order after all-world.
        // Written as the LITERAL 1 for the reason 0, 3 and 5 are: the geographic rungs are positions
        // in `hold_breadth_tier`'s ladder and have no named constant, unlike the optional sleeves
        // below. `developed_equity_tier` gives the sleeve a FOURTH index family against a shared cap
        // of 3, and here the cap does more than hide the fourth — `hold_family_first` would DROP an
        // incumbent family to seat it. The value is the measured family count and NOTHING ELSE:
        // (#220)'s rule, read off the census, never an argmax over outcomes.
        developed
    } else if tier == 3 && us > 0 {
        // (#231) …and the US sleeve carries its own, first in ladder order after all-world. Written
        // as the LITERAL 3 for the reason the line above is written as 0: the geographic rungs are
        // positions in `hold_breadth_tier`'s ladder and have no named constant, unlike the four
        // optional sleeves below. `ftse north america` gives the sleeve a FOURTH index family against
        // a shared cap of 3, so the cap would hide a whole exposure rather than another wrapper. The
        // value is the measured family count and NOTHING ELSE: (#220)'s rule, read off the census,
        // never an argmax over outcomes.
        us
    } else if tier == 5 && europe > 0 {
        // (#237) …and the Europe sleeve carries its own, next in ladder order after the US. Written
        // as the LITERAL 5 for the reason tiers 0 and 3 above are: the geographic rungs are positions
        // in `hold_breadth_tier`'s ladder and have no named constant, unlike the four optional
        // sleeves below. The `ftse developed europe ex uk` token gives the sleeve a FOURTH index
        // family against a shared cap of 3, so the cap would hide a whole exposure rather than
        // another wrapper. The value is the measured family count and NOTHING ELSE: (#220)'s rule,
        // read off the census, never an argmax over outcomes.
        europe
    } else if tier == SIZE_TIER as usize && size > 0 {
        // (#230) …and the small-cap sleeve carries its own, first in ladder order among the optional
        // sleeves. (#229) took it from one geography to every one and (#230) gave GEO the US
        // small-cap spellings, so it spans FOUR index families against a shared cap of 3 — the cap
        // would hide a whole exposure, not another wrapper. The value is the measured family count
        // and NOTHING ELSE: (#220)'s rule, read off the census, never an argmax over outcomes.
        size
    } else if tier == FACTOR_TIER as usize && factor > 0 {
        // (#228) …and the factor sleeve carries its own for the reason the two below it do: adding
        // "momentum" gives it a FOURTH index family against a shared cap of 3, so the cap would hide
        // a whole exposure rather than another wrapper. The value is the measured family count and
        // NOTHING ELSE — (#220)'s rule, read off the census, never an argmax over outcomes.
        factor
    } else if tier == SECTOR_TIER as usize && sector > 0 {
        sector
    } else if tier == COUNTRY_TIER as usize && country > 0 {
        // (#227) …and the country sleeve carries its own for the reason the sector sleeve does: the
        // shared cap of 3 would hide four whole FAMILIES, not another wrapper. The value is the
        // measured family count and NOTHING ELSE — (#220)'s rule, read off the census, never an
        // argmax over outcomes.
        country
    } else if tier == NASDAQ_TIER as usize && nasdaq > 0 {
        // (#239) …and the Nasdaq-100 sleeve carries its own, LAST in ladder order. The value is the
        // measured family count and NOTHING ELSE — (#220)'s rule, read off the census, never an
        // argmax. That count is ONE: all five admitted funds track the SAME index, so the sleeve is
        // one family wide and a cap above 1 would print a second wrapper of the row already shown.
        nasdaq
    } else {
        base
    }
}

/// (#202) Which TER ceiling a sleeve is judged against. Takes both caps rather than reading them,
/// so the choice itself is a pure function the mutation gate can reach — the knob is a process-wide
/// `OnceLock` read from config, so a test cannot flip it and an unreachable branch here would be an
/// ungraded one.
fn ter_cap_for(tier: u8, size_cap: f64, base_cap: f64) -> f64 {
    if tier == SIZE_TIER {
        size_cap
    } else {
        base_cap
    }
}

/// (#273) The AUM twin of [`ter_cap_for`]: the sector sleeve's own floor, or the base one.
///
/// WHY A SLEEVE-SCOPED FLOOR IS NOT A LOOSENING IN DISGUISE. The EUR 1B base floor is calibrated on
/// funds holding the WHOLE market. A GICS sector is ~1/11th of it, so that number is not a liquidity
/// test for a sector fund — it is a whole-market test applied to a slice. `(#237)` ARM 4 derived the
/// probed value from that ratio, `1e9 / 11 = 9e7`, and NOT from what it admits, which is what keeps
/// it clear of the argmax `(#220)`/`(#224)` forbid.
///
/// `0.0` = off = `base_floor`, byte-identical to what shipped (non-negotiable #1). A sector floor
/// ABOVE the base is a no-op rather than an error, for [`hold_effective_aum_floor`]'s reason and by
/// the same `min`: this can only ever LOWER the bar for this ONE sleeve, never raise it anywhere.
///
/// `(#237)` ARM 4 was built, measured and then REMOVED because it displaced a row: 2B7C.DE (iShares
/// S&P 500 Industrials) entered the `industrial` family and pushed out XDWI.L (Xtrackers MSCI World
/// Industrials), since a sleeve fills cheapest-TER-first WITHIN a family. THAT REASON IS GONE, and
/// not by assertion: `(#272)` keys the family on the benchmark index, those two funds track
/// different indices, and the shipped table prints BOTH. The two arguments built on top of the
/// displacement went with it — "no honest floor value avoids it", and the 14M-wide EUR 687M-701M
/// window that was the argmax. All three rested on the GEO word merging the two.
fn aum_floor_for(tier: u8, sector_floor: f64, base_floor: f64) -> f64 {
    if tier == SECTOR_TIER && sector_floor > 0.0 {
        sector_floor.min(base_floor)
    } else {
        base_floor
    }
}

/// (#233) Does this fund escape US dividend withholding entirely? True for a SWAP-based fund in the
/// US sleeve and nothing else. A synthetic fund holds a total-return swap rather than the shares, so
/// the counterparty delivers the index return GROSS and no US withholding is levied anywhere in the
/// chain — the fact `Quote::replication`'s own comment records ("swap-based US-index funds also
/// legally dodge dividend withholding — why they track so well").
///
/// TIER 3 ONLY, and that is a scope decision rather than a physical one. A US index pays 100% US
/// dividends, so the saving is the whole treaty gap and needs no weighting. A world fund is ~65-72%
/// US, which is a REAL saving too — but pricing it needs a per-tier US-weight table of judgement
/// values, and inventing one here would put four unmeasured numbers behind a knob that only needs
/// one. Outside tier 3 a swap fund is admitted and sorts on its real domicile and raw TER.
///
/// ONE definition (non-negotiable #4): both sort keys that care — [`net_ter`] and `picks::dom_rank`
/// — ask this, and neither re-spells the rule. That matters because the two are answering the SAME
/// question in different units, and the pair only works if they agree on which funds it applies to.
pub fn us_withholding_free(replication: Option<&str>, tier: u8) -> bool {
    tier == 3 && replication == Some("Swap")
}

/// (#233) The TER the CORE sleeve SORTS on: the headline number, less the withholding a swap fund at
/// the US tier does not pay. `credit` 0.0 is the shipped lane and makes this the identity, which is
/// non-negotiable #1.
///
/// The `9.9` sentinel for a missing TER lives HERE rather than at the call site it came from. It is
/// not a real TER — it is "sort me last", and the admission leg has already refused every fund that
/// could reach the sleeve without one, so it fires only if that leg is ever loosened.
///
/// Subtracting rather than adding a drag to physical funds is deliberate and equivalent: the sort is
/// WITHIN a tier, so a constant shift applied to every physical fund produces the identical order at
/// a larger diff. What it must NOT be read as is a claim that 0.03% is the true cost of an Irish
/// physical S&P 500 tracker — it is not; the true cost is ~0.21%, and this expresses the same gap
/// from the other side.
pub fn net_ter(ter: Option<f64>, tier: u8, replication: Option<&str>, credit: f64) -> f64 {
    let shown = ter.unwrap_or(9.9);
    if us_withholding_free(replication, tier) {
        shown - credit
    } else {
        shown
    }
}

/// (#388) The after-tax € a fund SWITCH adds over holding, `years` out. Switch: sell `value` now, pay
/// `tax` on a positive `gain` only (a realised loss is not credited, the after-tax footer's own rule),
/// rebuy the rest at `ter_to`, and pay tax on that new position's gain at the end. Hold: compound at
/// `ter_from` on the old basis (`value - gain`) and pay the deferred tax at the end. Both legs grow at `r`
/// gross less their TER (in %). Tax paid now is not lost, only its growth is, so the sign sits close to
/// `value × ΔTER` against `r × tax × gain` a year, and a loss position forfeits its future shield.
pub fn switch_edge(value: f64, gain: f64, ter_from: f64, ter_to: f64, tax: f64, r: f64, years: i32) -> f64 {
    let grow = |ter: f64| (1.0 + r - ter / 100.0).powi(years);
    let hold = value * grow(ter_from);
    let cash = value - tax * gain.max(0.0);
    let switched = cash * grow(ter_to);
    (switched - tax * (switched - cash).max(0.0)) - (hold - tax * (hold - (value - gain)).max(0.0))
}

/// The geographic tier of an ALREADY-lowercased name, or None when no geography token matches or a
/// NARROW token disqualifies it, read with the shipped sleeve knobs. `hold_breadth_tier` reads it;
/// `hold_miss_leg_with` calls [`geo_tier_at`] with the knobs passed, so on the shipped knobs the two
/// agree.
fn geo_tier(n: &str) -> Option<u8> {
    geo_tier_at(
        n,
        crate::config::hold_size_sleeve_ter(),
        crate::config::hold_factor_sleeve(),
        crate::config::hold_sector_sleeve(),
        crate::config::hold_per_tier_country(),
        crate::config::hold_per_tier_nasdaq(),
        crate::config::hold_per_tier_developed(),
    )
}

/// (#204) [`geo_tier`] with the size sleeve's cap PASSED rather than read, for the reason
/// [`ter_cap_for`] already records: the knob is a process-wide `OnceLock` no test can flip, so every
/// branch that only fires with the sleeve ON is a branch the mutation gate cannot reach. Threading
/// the cap is what makes the whole `(#202)` admission path gradeable, not just its leaf helpers.
fn geo_tier_at(
    n: &str,
    size_cap: f64,
    factor_on: bool,
    sector_on: bool,
    country_cap: usize,
    nasdaq_cap: usize,
    developed_cap: usize,
) -> Option<u8> {
    if let Some(first) = narrow_hit(n) {
        // (#202) …unless the only narrow thing about it is market cap, and the sleeve is switched on.
        // (#217) …or the only narrow thing about it is a factor tilt, and THAT sleeve is on. The two
        // are mutually exclusive by construction (`SIZE` and `FACTOR` share no token, and each
        // demands no OTHER narrow token fires), so the `or_else` cannot mask a decision — it reads
        // as "whichever sleeve claims it", and neither claiming it is still the shipped refusal.
        // (#218) …or the only narrow thing about it is a sector, and the THIRD sleeve is on. All
        // three stay mutually exclusive: `SIZE`, `FACTOR` and `SECTOR` share no token, and each
        // demands no OTHER narrow token fires (bar `SECTOR_OK`, which no other sleeve names).
        // (#239) …or the only narrow thing about it is that it is the Nasdaq-100, and the FIFTH
        // sleeve is on. Chained LAST, and the four stay mutually exclusive: `NASDAQ_NARROW` is in
        // none of `SIZE`, `FACTOR` or `SECTOR`, and each arm demands `first` be its OWN token, so no
        // fund any sibling already claims can move to this one. That is the ZERO REMOVALS argument
        // and the Nasdaq sleeve asserts in `pure_logic` are what hold it true.
        return size_sleeve_tier(n, first, size_cap)
            .or_else(|| factor_sleeve_tier(n, first, factor_on))
            .or_else(|| sector_sleeve_tier(n, first, sector_on))
            .or_else(|| nasdaq_sleeve_tier(n, first, nasdaq_cap));
    }
    // (#227) …and the fourth sleeve answers HERE, on the fall-through, never inside the branch
    // above: a single-market fund carries no tilt word and no geography, so it is the one sleeve
    // whose funds never reach `narrow_hit`'s arm. `geo_hit` FIRST, so a fund with any geography
    // keeps the sleeve it already had and no existing placement can move.
    // (#251) …and the sixth arm answers LAST, on the same fall-through and for the same reason: a
    // developed-world tracker that names no index carries no geography token either, so `geo_hit`
    // has already had its say and no fund it claims can move to this one. ZERO REMOVALS by ordering.
    geo_hit(n)
        .or_else(|| country_sleeve_tier(n, country_cap))
        .or_else(|| developed_equity_tier(n, developed_cap))
}

/// Diversification tier of a broad-index fund, for ordering the buy-and-hold CORE broadest-first.
/// 0 = all-world (whole planet), 1 = developed, 2 = emerging, 3 = US, 4 = ex-US, 5 = Europe,
/// 6 = Japan, 7 = Asia-Pacific, then the five optional sleeves up to `HOLD_TIERS - 1` (named in
/// `HOLD_TIER_LABELS`). Assumes the breadth leg of `hold_miss_leg` already held; a name that does
/// not match lands in `FACTOR_TIER` rather than panicking, and the CORE never prints it because the
/// filter ran first.
pub fn hold_breadth_tier(name: &str) -> u8 {
    // (#218) PINNED to `FACTOR_TIER` rather than spelled `HOLD_TIERS - 1`. That expression silently
    // followed the ladder every time a sleeve was added — it meant `SIZE_TIER` before (#217) and
    // would mean `SECTOR_TIER` now — so a geography-less name kept changing sleeves, and would have
    // landed in one that is INVISIBLE while its knob is off. The value here is unchanged (it is what
    // the expression already evaluated to), and it no longer moves on its own.
    // (#217) that fallback is `FACTOR_TIER`, not `SIZE_TIER`. It is STRICTLY safer than it was:
    // the trap `hold_miss_leg` documents is a geography-less name inheriting a sleeve's own TER
    // ceiling, and the factor sleeve deliberately has none — [`ter_cap_for`] hands `FACTOR_TIER` the
    // base cap. A name that reaches here still never prints, because leg 0 refused it first.
    geo_tier(&name.to_lowercase()).unwrap_or(FACTOR_TIER)
}

/// Is this quote a genuine buy-and-hold-20yr CORE holding — independent of the momentum SCORE, which
/// ranks recent runners and buries broad index funds at 0.0? Display-only `H` flag driver: broad
/// index + cheap + physical + accumulating + large + EU-domiciled, all read from facts already on the
/// row (no fetch, no scoring). The numeric legs (Acc / Full / AUM Some) only hold on BF-fund rows, so
/// stocks/crypto and factless venue funds return false naturally.
/// The "ucits" name token gates UCITS-ness (the wrapper), while the real country now rides
/// `Quote.domicile` (ISIN prefix) and orders the CORE shortlist. Deliberately NO domicile hard gate
/// here: watchlist-only runs have `domicile: None` and missing data must not kill the flag — the
/// same stance as the AUM gate.
pub fn hold_suitable(q: &Quote) -> bool {
    hold_miss_reason(q).is_none()
}

/// (#199) The CORE admission legs, in the order [`hold_miss_leg`] walks them, indexed BY the number
/// it returns. Display labels for the funnel line — short on purpose, because all six print on one
/// row. A seventh tally slot past the end is "qualified"; see [`picks::hold_funnel`](crate::picks::hold_funnel).
pub const HOLD_LEGS: [&str; 6] =
    ["not broad-index", "no UCITS", "TER", "replication", "not Acc", "AUM"];

/// (#287) A printable name per breadth tier, indexed BY what [`hold_breadth_tier`] returns. The
/// same idea as [`HOLD_LEGS`] one line up and for the same reason: the tiers were describable only
/// in that function's prose, so a caller wanting to say WHICH market a CORE row covers had either to
/// re-derive the mapping or print a bare integer. `size` prints these when it names the vetted holds
/// its spill does not fund.
///
/// The five optional sleeves are a DESCENDING chain off `HOLD_TIERS` (`SIZE_TIER = FACTOR_TIER - 1`,
/// … , `NASDAQ_TIER = HOLD_TIERS - 1`), so their positions here are not independently chosen and
/// cannot be eyeballed — `pure_logic` asserts each one against
/// its own constant rather than against a literal index.
pub const HOLD_TIER_LABELS: [&str; HOLD_TIERS] = [
    "all-world", "developed", "emerging", "US", "ex-US", "Europe", "Japan", "Asia-Pac", // geographic, broadest first
    "size", "factor", "sector", "country", "NASDAQ", // the five optional sleeves, in chain order
];

/// (#288) The broadest tier [`hold_breadth_tier`] can return — the top of the geographic half, and
/// the only market whose name `size`'s spill sentence has ever been allowed to hardcode. A named
/// constant because the alternative is the literal `0` sprinkled through callers that ask "is this
/// row the whole market?", which is precisely the eyeballed-index problem the optional sleeves'
/// descending chain already solved for the other end of this array.
pub const ALL_WORLD_TIER: u8 = 0;

/// (#296) The US tier, the one `size::spill_split` weights above the others. Named for the same reason.
pub const US_TIER: u8 = 3;

/// (round 49) The FIRST hold-core leg this quote fails, as a printable reason — None = passes all
/// (i.e. `hold_suitable`). Single source of truth: hold_suitable IS this function's is_none(), so
/// the H flag and the printed reason can never disagree. Leg order = cheapest check first, and the
/// TER cap note lives here: `hold_max_ter` ships 0.25 so FTSE All-World (VWCE/VWRL, 0.22%) — the
/// canonical one-fund hold — qualifies; below that is S&P/World territory (0.03–0.20%). The reason
/// string formats the cap from the knob, so it cannot quote a number the check did not use.
/// ter_shown/aum_shown: Yahoo fallback counts here (display-side flag), the score does NOT see it —
/// which also means this leg and the score's TER damp read two different fields; see (#102).
pub fn hold_miss_reason(q: &Quote) -> Option<String> {
    hold_miss_leg(q).map(|(_, msg)| msg)
}

/// (#199) The same six legs, plus the INDEX of the one that answered — the whole of
/// [`hold_miss_reason`], which is now a one-line wrapper over this so there is still exactly ONE
/// definition of the admission decision (non-negotiable #4) and not one caller had to change.
///
/// The index exists because nothing could bucket the verdict before: the message is formatted with
/// live values ("TER 0.30% > 0.25% cap"), so a tally keyed on it would key on the fund's numbers.
/// [`picks::hold_funnel`](crate::picks::hold_funnel) reads the index and nothing else. Ten rounds of admission work guessed
/// which leg was binding because this number was thrown away on every one of the ~4300 funds that
/// computes it.
pub fn hold_miss_leg(q: &Quote) -> Option<(usize, String)> {
    // (#202) leg 0 KEEPS the tier it computed instead of throwing it away and re-deriving it at the
    // TER leg — `hold_breadth_tier` would answer `SIZE_TIER` for a name with no geography at all
    // (its `unwrap_or` fallback is the last tier), so re-asking there would hand the size cap to
    // anything that reached it by another route. One lookup, one definition (non-negotiable #4).
    hold_miss_leg_with(
        q,
        crate::config::hold_allow_swap(),
        crate::config::hold_allow_unknown_ter(),
        crate::config::hold_size_sleeve_ter(),
        crate::config::hold_factor_sleeve(),
        crate::config::hold_sector_sleeve(),
        crate::config::hold_per_tier_country(),
        crate::config::hold_per_tier_nasdaq(),
        crate::config::hold_per_tier_developed(),
    )
}

/// (#204) The six legs with the size sleeve's TER cap PASSED rather than read — see [`geo_tier_at`].
/// `size_cap` 0.0 is the shipped lane; any positive value opens the sleeve, and only then can a name
/// carrying a `NARROW` token be refused by a leg OTHER than breadth, which is the case
/// `picks::near_miss_reason` had to be fixed for and no test could construct before.
pub fn hold_miss_leg_with(
    q: &Quote,
    allow_swap: bool,
    allow_unknown_ter: bool,
    size_cap: f64,
    factor_on: bool,
    sector_on: bool,
    country_cap: usize,
    nasdaq_cap: usize,
    developed_cap: usize,
) -> Option<(usize, String)> {
    let lower = q.name.to_lowercase();
    let Some(tier) =
        geo_tier_at(&lower, size_cap, factor_on, sector_on, country_cap, nasdaq_cap, developed_cap)
    else {
        return Some((0, "not a broad-index name (sector/thematic/factor tilt)".into()));
    };
    hold_miss_leg_at(q, tier, allow_swap, allow_unknown_ter, size_cap)
}

/// (#269) The EFFECTIVE CORE admission AUM floor: the relaxed floor when it is armed, else the
/// strict one. ONE definition (non-negotiable #4) — the AUM leg filters on it, the leg's printed
/// reason quotes it, and four tests assert against it. Those three disagreeing is exactly how a
/// reason starts naming a bar the filter did not use, which is what `(#102)` named `hold_max_ter`
/// to prevent and what `(#267)` re-stated when it named this floor.
///
/// Parameters, not reads, for `(#204)`'s reason: a process-wide `OnceLock` is a knob no test can
/// flip, so a branch reachable only on an off-default is one the mutation gate cannot grade.
///
/// A relaxed floor ABOVE the strict one is a no-op by this `min` rather than an error: the knob can
/// only ever LOWER the bar, never raise it.
pub fn hold_effective_aum_floor(strict: f64, relaxed: f64) -> f64 {
    if relaxed > 0.0 {
        strict.min(relaxed)
    } else {
        strict
    }
}

/// (#269) …and how that floor is SPELLED in the reject reason: EUR-billions with a trailing ".0"
/// dropped, so the 1e9 default still prints "€1B floor" exactly as it always has (non-negotiable #1)
/// while 5e8 prints "€0.5B". `strip_suffix` and not `trim_end_matches`: the latter eats BOTH zeros
/// of "10.0". Shared with the tests so a fixture cannot pin a spelling the message does not use.
/// (#1022) …now to the nearest €1M with no trailing zeros, and the fund's own AUM is spelled by the
/// same helper. One decimal printed "AUM €0.5B < €0.5B floor" for a fund €1M under the 5e8 floor,
/// and the 9e7 sector-sleeve floor as "€0.1B"; now they read "€0.499B < €0.5B" and "€0.09B".
pub fn hold_aum_floor_label(floor: f64) -> String {
    format!("{}", (floor / 1e6).round() / 1e3)
}

/// (#203) Legs 1..5 for a fund ALREADY placed in `tier` — every leg of [`hold_miss_leg`] except the
/// breadth one, split out so [`hold_miss_but_breadth`] can ask the other five without re-spelling a
/// single one of them (non-negotiable #4). `tier` is read at exactly two sites, [`ter_cap_for`] and
/// [`aum_floor_for`].
fn hold_miss_leg_at(
    q: &Quote,
    tier: u8,
    allow_swap: bool,
    allow_unknown_ter: bool,
    size_cap: f64,
) -> Option<(usize, String)> {
    // (#102) the name token, OR — behind the knob — an EU domicile, which is the FACT the token is a
    // proxy for. `domicile: None` still falls back to the name, so missing data cannot newly pass.
    // (#1037) NON_EU is a blocklist, so "not on it" also passed Swiss, UK and Channel Islands funds
    // and XS (ETP/ETC note) ISINs; none of those is a UCITS domicile.
    let eu_domiciled = crate::config::hold_ucits_or_domicile()
        && q.domicile.as_deref().is_some_and(|d| {
            d.len() >= 2 && !NON_EU.contains(&&d[..2]) && !matches!(&d[..2], "CH" | "GB" | "JE" | "GG" | "XS")
        });
    if !q.name.to_lowercase().contains("ucits") && !eu_domiciled {
        return Some((1, "no UCITS token in the name".into()));
    }
    // (#202) the size sleeve carries its own ceiling: world small-cap funds run ~0.35% against a
    // 0.25% cap fitted to all-world trackers, so one shared number cannot admit both.
    let cap = ter_cap_for(tier, size_cap, crate::config::hold_max_ter());
    // (#240) missing data PASSES behind the knob (non-negotiable #5), the third leg to be fixed this
    // way after (#233) did replication and (#224) did AUM. `ter_shown()` is BF's expense ratio with
    // the Yahoo TER as fallback, so None means BOTH feeds were silent — a datum never fetched, not a
    // dear fund. The OVER-CAP arm below is deliberately outside the knob and answers at BOTH
    // settings: a cost we DO know and dislike still refuses, so this can never buy an expensive
    // fund. Safe to admit because `net_ter(None, ..)` sorts the fund LAST (the 9.9 sentinel), so it
    // can only take a sleeve slot that would otherwise print nothing.
    match q.ter_shown() {
        None if !allow_unknown_ter => return Some((2, "TER unknown".into())),
        Some(t) if t > cap => return Some((2, format!("TER {t:.2}% > {cap:.2}% cap"))),
        _ => {}
    }
    // (round 53) physical FAMILY, not literal "Full": this leg exists to exclude swap counterparty
    // risk over a decades hold, but requiring Full replication structurally excluded every large
    // all-world fund — VWRA (€43B), iShares ACWI (€29B), SPDR ACWI (€14B) all sample ("Optimised",
    // the norm for a 3000+ name index; BF verified live 2026-07) — keeping the CORE tier-0 slot
    // permanently empty. Optimised/Sample/Hybrid hold the stocks; Swap and unknown still fail.
    // (#233) …and `allow_swap` retires the whole leg. Note what the ORIGINAL spelling refused: not
    // just `Some("Swap")` but `None` as well, so a fund BF simply never told us about died here on a
    // datum that was never fetched. `fetch::bf_row_meta` records `replicationMethod` present on only
    // 70% of BF rows and, unlike the share-class leg one line down, replication has no name fallback
    // — so that was roughly three funds in ten, refused against non-negotiable #5. The identical
    // shape (#224) found on the AUM leg two legs later.
    //
    // The knob does not separate the two halves, because turning it on exhausts the match: admit
    // "Swap" and admit unknown and the leg refuses nobody. It stays in `HOLD_LEGS` at index 3
    // regardless, INERT, so the funnel histogram keeps its shape and prints a visible 0.
    if !allow_swap && !matches!(q.replication, Some("Full" | "Opt" | "Samp" | "Hybr")) {
        return Some((3, format!("replication {} (needs physical)", q.replication.unwrap_or("unknown"))));
    }
    if q.use_of_profits != Some("Acc") {
        return Some((4, format!("share class {} (needs Acc)", q.use_of_profits.unwrap_or("unknown"))));
    }
    // (#224) missing AUM PASSES (non-negotiable #5). This leg used `is_some_and`, which is false for
    // None, so a fund BF and the Yahoo fallback both missed was refused for data we never had — the
    // opposite stance to `growth_min_aum_etf`, the repo's other AUM gate, whose receipt reads
    // "None-AUM names are NOT gated (missing data is not a small fund; BF only covers its venue)".
    // Two gates, one field, one of them argued. A KNOWN AUM below the floor still refuses.
    // (#267) the floor is a NAMED knob, not the `1e9` literal it was -- the last bare number among
    // these legs. The message formats ITS OWN floor from the same field (non-negotiable #4), so the
    // printed reason cannot quote a bar the comparison did not use. The `if let Some` above is
    // (#224)'s fix and is deliberately untouched: missing AUM still PASSES.
    // (#269) …and there are now TWO floors. The relaxed one admits down to a LOWER number, and
    // `picks::hold_core_list` then keeps only those admissions whose index family its sleeve does not
    // already show — so this leg asks the WEAKER question and the guard asks the rest. Splitting it
    // that way is FORCED, not stylistic: this leg sees one fund and cannot know what its sleeve holds.
    // 0.0 = off, `min` never picks it, and the effective floor is `hold_min_aum_eur` exactly as it
    // shipped (non-negotiable #1). A relaxed floor ABOVE the strict one is a no-op by the same `min`
    // rather than an error: this knob can only ever LOWER the bar, never raise it.
    // The message below still formats from the EFFECTIVE floor (non-negotiable #4), so a fund refused
    // at 5e8 says "€0.5B floor" and cannot quote the 1e9 the comparison did not use.
    // (#273) …and a THIRD floor, scoped to ONE sleeve rather than to a fund's family. It composes
    // as a further `min` on top of the pair above, and it is read here beside them rather than
    // threaded as a parameter for the reason those two are: the DECISION lives in `aum_floor_for`,
    // which takes both numbers as arguments and carries its own direct test, which is the split
    // `(#271)` paid to learn. `hold_miss_but_breadth` passes tier 0, so this is inert there with no
    // call-site change — tier 0 is never `SECTOR_TIER`.
    let min_aum = aum_floor_for(
        tier,
        crate::config::hold_sector_sleeve_aum(),
        hold_effective_aum_floor(
            crate::config::hold_min_aum_eur(),
            crate::config::hold_min_aum_eur_new_family(),
        ),
    );
    if let Some(a) = q.aum_shown() {
        if a < min_aum {
            let (aum, floor) = (hold_aum_floor_label(a), hold_aum_floor_label(min_aum));
            return Some((5, format!("AUM €{aum}B < €{floor}B floor")));
        }
    }
    None
}

/// (#203) Would this fund clear every leg BUT breadth? The question `picks::geo_miss_census` asks of
/// the ~4100 names leg 0 refuses, to tell the two populations inside it apart: a stock or a bond fund
/// with no geography at all, versus a genuinely broad tracker whose index `GEO` simply cannot spell.
/// Only the second is supply, and only the second is a bug.
///
/// Tier 0 (all-world) is passed deliberately: it makes [`ter_cap_for`] apply the BASE cap, never the
/// size sleeve's, so a hypothetical admission is priced against the lane's own ceiling and the answer
/// does not move when `hold_size_sleeve_ter` does.
pub fn hold_miss_but_breadth(q: &Quote, allow_swap: bool, allow_unknown_ter: bool) -> Option<(usize, String)> {
    hold_miss_leg_at(q, 0, allow_swap, allow_unknown_ter, 0.0)
}

/// Pick the newest FULINS_C download link out of a FIRDS registry payload. Handles both registry
/// shapes: ESMA's Solr (`response.docs[].{file_name,download_link}`) and the FCA's Elasticsearch
/// (`hits.hits[]._source.{file_name,download_link}`). Newest = max file_name — the date is
/// embedded (`FULINS_C_YYYYMMDD_…`) so lexicographic order IS date order, no date parsing needed.
/// None on a missing/reshaped/empty payload — the caller then degrades to the cached list.
pub fn firds_latest_fulins_link(payload: &Value) -> Option<String> {
    let docs = payload
        .pointer("/response/docs")
        .or_else(|| payload.pointer("/hits/hits"))?
        .as_array()?;
    docs.iter()
        .filter_map(|d| {
            let d = d.get("_source").unwrap_or(d);
            let name = d.get("file_name")?.as_str()?;
            let link = d.get("download_link")?.as_str()?;
            name.starts_with("FULINS_C_")
                .then(|| (name.to_string(), link.to_string()))
        })
        .max()
        .map(|(_, link)| link)
}

/// Scan a FIRDS FULINS_C reference-data XML (ESMA or FCA weekly full dump) for exchange-traded
/// fund ISINs. Each `FinInstrmGnlAttrbts` record carries Id (ISIN) / FullNm / optional ShrtNm /
/// ClssfctnTp (CFI). Kept rows need ALL of: CFI class `CE*` (exchange-traded collective
/// investment vehicles — the class also covers Danish/Swiss listed mutual funds, same pollution
/// as the SIX FU segment, hence the same "etf"/"ucits" name funnel), an ETF/UCITS name token,
/// and a domicile prefix outside the non-EU blocklist (the dumps carry thousands of US/CA/Asia
/// funds traded on EU MTFs that an EU retail account can't buy — PRIIPs). Read as plain text
/// (ESMA is single-line, the FCA file pretty-printed — hence `\s*`); a real XML parser buys
/// nothing here. Sorted + deduped (an ISIN appears once per trading venue).
pub fn firds_etf_isins(xml: &str) -> Vec<String> {
    let re = regex::Regex::new(
        r"<FinInstrmGnlAttrbts>\s*<Id>([A-Z]{2}[0-9A-Z]{9}[0-9])</Id>\s*<FullNm>([^<]*)</FullNm>\s*(?:<ShrtNm>[^<]*</ShrtNm>\s*)?<ClssfctnTp>CE",
    )
    .unwrap();
    let mut out: Vec<String> = re
        .captures_iter(xml)
        .filter_map(|c| {
            let isin = c.get(1)?.as_str();
            let name = c.get(2)?.as_str().to_lowercase();
            ((name.contains("etf") || name.contains("ucits")) && !NON_EU.contains(&&isin[..2]))
                .then(|| isin.to_string())
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Titles across yfinance/Yahoo schemas (flat `title`, nested `content.title`).
pub fn headline_titles(news_items: &[Value]) -> Vec<String> {
    let nonempty = |v: &Value, key: &str| -> Option<String> {
        v.get(key)
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    };
    let mut out = Vec::new();
    for n in news_items {
        let title = nonempty(n, "title")
            .or_else(|| n.get("content").and_then(|c| nonempty(c, "title")));
        if let Some(t) = title {
            out.push(t);
        }
    }
    out
}

/// Where the price comes from: the configured quote-page template with `{ticker}` filled.
pub fn source_url(template: &str, ticker: &str) -> String {
    template.replace("{ticker}", ticker)
}

/// Human-readable name from a Yahoo info/meta value; ticker if absent.
pub fn name_of(info: &Value, ticker: &str) -> String {
    let pick = |key: &str| info.get(key).and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    // longName first: it carries the real fund name ("iShares Core MSCI World UCITS ETF") where the
    // shortName is a truncated registrant blob ("ISHARES III PLC ISHRS CORE MSCI"). shortName is the
    // fallback when meta omits longName (common for crypto/FX). Equities read the same either way.
    pick("longName")
        .or_else(|| pick("shortName"))
        .unwrap_or(ticker)
        .trim()
        .to_string()
}

/// CA base rate: 3-month Euribor × series multiplier + spread, capped, floored at 0.
/// The permanence premium is added on top per holding year, and is NOT capped.
///
/// None when the series has no published formula (Série A) — the caller prints unknown rather than
/// substituting a number, see `CaSeries::mult`.
pub fn ca_base_rate(euribor_3m: f64, mult: Option<f64>, spread: f64, cap: Option<f64>) -> Option<f64> {
    let raw = euribor_3m * mult? + spread;
    Some(f64::max(0.0, cap.map_or(raw, |c| f64::min(raw, c))))
}

/// (latest_year, latest_rate) from {year->rate}. Nones if empty. (#891) The 10y/30y averages it once
/// returned had no reader outside its own test (both callers dropped them), so they are gone.
pub fn inflation_summary(series: &BTreeMap<i32, f64>) -> (Option<i32>, Option<f64>) {
    series.last_key_value().map_or((None, None), |(&y, &v)| (Some(y), Some(v)))
}

/// Cumulative price rise over the last `years` years, compounding each year's annual CPI
/// rate (the "true" erosion: +3%/yr for 10y ≈ +34%, not +30%). `None` when the series can't
/// reasonably cover the horizon — so we don't pass a much shorter span off as the full one (that's
/// what made the keyless 10y US window report an identical 10Y and 20Y). One year of slack is
/// allowed: a level→YoY series ALWAYS loses its earliest in-window year (no prior-year base to
/// divide by), so a true N-year horizon yields N−1 rates at best; n/a only kicks in at ≥2 short.
pub fn inflation_compounded(series: &BTreeMap<i32, f64>, years: usize) -> Option<f64> {
    if series.len() + 1 < years {
        return None;
    }
    let vals: Vec<f64> = series.values().cloned().collect(); // BTreeMap -> year-ascending
    let tail = &vals[vals.len().saturating_sub(years)..]; // saturating: the 1yr-slack case has years == len+1
    let factor = tail.iter().fold(1.0, |f, r| f * (1.0 + r / 100.0));
    Some((factor - 1.0) * 100.0)
}

/// (#486) The Bonds table's horizons, in years: the Inflation table's set plus 1Y and 27Y.
pub const BOND_YEARS: [i32; 8] = [1, 2, 5, 10, 20, 27, 30, 40];

/// (#486) A FRED `fredgraph.csv` download (`observation_date,ID`, then `YYYY-MM-DD,value` per month)
/// as {month index -> value}, the index being year * 12 + month0 so a span is plain arithmetic. The
/// header and FRED's `.` (no observation) drop out; anything else unparseable reads empty.
pub fn parse_fred_monthly(v: &Value) -> BTreeMap<i32, f64> {
    v.as_str()
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (date, value) = line.split_once(',')?;
            let date = NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d").ok()?;
            Some((date.year() * 12 + date.month0() as i32, value.trim().parse().ok()?))
        })
        .collect()
}

/// (#1219) The S&P 500's dividend yield a year by month, keyed as [`parse_fred_monthly`], from the
/// Shiller monthly table (`Date,SP500,Dividend,...`, the dividend a trailing year's): Dividend over
/// SP500, for months that print both above 0.
pub fn parse_shiller_yield(v: &Value) -> BTreeMap<i32, f64> {
    v.as_str()
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut f = line.split(',').map(str::trim);
            let date = NaiveDate::parse_from_str(f.next()?, "%Y-%m-%d").ok()?;
            let (px, div): (f64, f64) = (f.next()?.parse().ok()?, f.next()?.parse().ok()?);
            (px > 0.0 && div > 0.0).then(|| (date.year() * 12 + date.month0() as i32, div / px))
        })
        .collect()
}

/// (#1220) The 10y US government yield in % a year by month, keyed as [`parse_fred_monthly`], from the
/// same Shiller table's sixth column (`Long Interest Rate`), for months that print one above 0.
pub fn parse_shiller_long(v: &Value) -> BTreeMap<i32, f64> {
    v.as_str()
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(',').map(str::trim).collect();
            let date = NaiveDate::parse_from_str(f.first()?, "%Y-%m-%d").ok()?;
            let y: f64 = f.get(5)?.parse().ok()?;
            (y > 0.0).then(|| (date.year() * 12 + date.month0() as i32, y))
        })
        .collect()
}

/// (#1238) The S&P 500's trailing earnings yield in %, keyed as [`parse_fred_monthly`] by the first month a
/// reader could act on it: last month's SP500 under the Earnings printed three months back (the table's E is a
/// quarterly figure spread over months, so it lands late), from the same Shiller table's fourth column.
/// A month missing either price or earnings above 0 drops out.
pub fn parse_shiller_ep(v: &Value) -> BTreeMap<i32, f64> {
    let (mut px, mut e) = (BTreeMap::new(), BTreeMap::new());
    for line in v.as_str().unwrap_or_default().lines() {
        let f: Vec<&str> = line.split(',').map(str::trim).collect();
        let Some(date) = f.first().and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()) else { continue };
        let k = date.year() * 12 + date.month0() as i32;
        let num = |i: usize| f.get(i).and_then(|x| x.parse::<f64>().ok()).filter(|x| *x > 0.0);
        if let Some(p) = num(1) {
            px.insert(k + 1, p);
        }
        if let Some(x) = num(3) {
            e.insert(k + 3, x);
        }
    }
    px.into_iter().filter_map(|(k, p)| Some((k, 100.0 * e.get(&k)? / p))).collect()
}

/// (#1226) A Cboe daily index history (`DATE,BXM`, then `MM/DD/YYYY,close` a day) as {day number
/// (`num_days_from_ce`) -> close}, for closes above 0; the header and anything unparseable drop out.
pub fn parse_cboe_daily(v: &Value) -> BTreeMap<i32, f64> {
    v.as_str()
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (date, value) = line.split_once(',')?;
            let date = NaiveDate::parse_from_str(date.trim(), "%m/%d/%Y").ok()?;
            let px: f64 = value.trim().parse().ok()?;
            (px > 0.0).then(|| (date.num_days_from_ce(), px))
        })
        .collect()
}

/// (#486) One month's total return on a constant-maturity 10Y government bond: bought at par last
/// month, so its coupon `c` is last month's yield, and sold a month older at this month's yield `y`
/// (both % a year). Coupon accrual plus the price change; annual coupons and compounding. This is the
/// standard way to rebuild a bond return from a yield series alone (Swinkels 2019), and it is a
/// model: no fees, no credit events, and the monthly yield is an average, not a close.
pub fn bond_month_return(c: f64, y: f64) -> f64 {
    let (c, y, n) = (c / 100.0, y / 100.0, 10.0 - 1.0 / 12.0);
    let disc = (1.0 + y).powf(-n);
    let price = if y == 0.0 { 1.0 + c * n } else { c / y * (1.0 - disc) + disc };
    price - 1.0 + c / 12.0
}

/// (#486) The yields chained into a wealth index, 1.0 at the first month. A missing month ENDS the
/// chain: only the run of consecutive months up to the newest one is kept, so a horizon reaching
/// back past a gap reads — (#639), as past a record's start, instead of splicing two unrelated
/// stretches together.
pub fn bond_index(yields: &BTreeMap<i32, f64>) -> BTreeMap<i32, f64> {
    let mut out = BTreeMap::new();
    let mut prev: Option<(i32, f64, f64)> = None; // (month, yield, level)
    for (&m, &y) in yields {
        let level = match prev {
            Some((pm, c, level)) if pm + 1 == m => level * (1.0 + bond_month_return(c, y)),
            _ => {
                out.clear();
                1.0
            }
        };
        out.insert(m, level);
        prev = Some((m, y, level));
    }
    out
}

/// (#486) Total % gained over the last `years` years of a wealth index; None when the index does
/// not reach back that far.
pub fn bond_cum(index: &BTreeMap<i32, f64>, years: i32) -> Option<f64> {
    let (&last, &end) = index.last_key_value()?;
    Some((end / index.get(&(last - 12 * years))? - 1.0) * 100.0)
}

/// Parse a Eurostat JSON-stat monthly annual-rate payload into {year -> annual %}: the sparse
/// `value` map is keyed by the `time` index POSITION, positions sorted so the last month of a
/// year wins (a partial current year resolves to its newest month YoY — same stance as the
/// BLS/PT parses). Junk shapes parse to empty. Reads the COICOP-2018 series (prc_hicp_minr).
pub fn parse_eurostat_hicp(d: &Value) -> BTreeMap<i32, f64> {
    let mut out = BTreeMap::new();
    let idx = d.pointer("/dimension/time/category/index").and_then(|v| v.as_object());
    let val = d.get("value");
    if let (Some(idx), Some(val)) = (idx, val) {
        let mut pairs: Vec<(&String, i64)> =
            idx.iter().map(|(k, v)| (k, v.as_i64().unwrap_or(0))).collect();
        pairs.sort_by_key(|(_, p)| *p);
        for (tm, pos) in pairs {
            if let (Some(Ok(year)), Some(rate)) = (
                tm.get(..4).map(|y| y.parse::<i32>()),
                val.get(pos.to_string()).and_then(|v| v.as_f64()),
            ) {
                out.insert(year, rate); // last month of a year wins
            }
        }
    }
    out
}

/// Detect a frozen-but-non-empty inflation feed: every parser inserts the current year once
/// its first YoY print lands (by mid-Feb), so from March onward a healthy feed always carries
/// the current year. Returns the stale latest year, or None when healthy / empty (empty has
/// its own ERROR path) / before March (grace: last year's max is still legitimate).
pub fn infl_series_stale(
    series: &BTreeMap<i32, f64>,
    today: chrono::NaiveDate,
) -> Option<i32> {
    use chrono::Datelike;
    let max_year = *series.keys().next_back()?;
    (today.month() >= 3 && max_year < today.year()).then_some(max_year)
}

/// Parse the BLS public API (v1) CPI-U response into {year -> annual %}. The series is the
/// index LEVEL (e.g. CUUR0000SA0) by month, so convert to a rate: for each year, the rate is
/// (its latest month with a prior-year same-month) / (that prior-year value) − 1. A complete
/// year resolves to Dec-over-Dec; the current partial year to its newest month YoY — matching
/// how the EU/PT series use "last month of the year". Empty on a malformed payload.
/// Called once per POST year-window by `fetch_us_inflation`, results merged — so it only needs
/// each year's predecessor present within the window it's handed (windows overlap by 1 year).
pub fn parse_bls_cpi(d: &Value) -> BTreeMap<i32, f64> {
    let mut idx: BTreeMap<(i32, u32), f64> = BTreeMap::new(); // (year, month) -> index level
    let rows = d.pointer("/Results/series/0/data").and_then(|v| v.as_array());
    for r in rows.into_iter().flatten() {
        let year = r.get("year").and_then(|v| v.as_str()).and_then(|s| s.parse::<i32>().ok());
        let value = r.get("value").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok());
        let month = r
            .get("period")
            .and_then(|v| v.as_str())
            .and_then(|p| p.strip_prefix('M'))
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|m| (1..=12).contains(m)); // skip M13 (annual average)
        if let (Some(y), Some(m), Some(v)) = (year, month, value) {
            idx.insert((y, m), v);
        }
    }
    let mut out = BTreeMap::new();
    for (&(y, m), &v) in &idx {
        // BTreeMap is key-sorted -> larger m for a year is seen later -> latest month wins
        if let Some(&prev) = idx.get(&(y - 1, m)).filter(|&&p| p > 0.0) {
            out.insert(y, (v / prev - 1.0) * 100.0);
        }
    }
    out
}

/// Parse a BPstat-style JSON-stat payload into {year -> rate}, last month of each year
/// winning. The date index may be a JSON **array** of date strings (BPstat's actual
/// shape — already chronological and parallel to `value`) OR a `{date: position}` object;
/// `value` is an array. Handling only the object form was the Portugal-inflation bug.
pub fn parse_pt_series(d: &Value) -> BTreeMap<i32, f64> {
    let mut out = BTreeMap::new();
    let Some(idx) = d.pointer("/dimension/reference_date/category/index") else {
        return out;
    };
    let Some(values) = d.get("value").and_then(|v| v.as_array()) else {
        return out;
    };
    let dates: Vec<&str> = if let Some(arr) = idx.as_array() {
        arr.iter().filter_map(|v| v.as_str()).collect()
    } else if let Some(obj) = idx.as_object() {
        let mut pairs: Vec<(&str, i64)> =
            obj.iter().filter_map(|(k, v)| Some((k.as_str(), v.as_i64()?))).collect();
        pairs.sort_by_key(|(_, p)| *p); // chronological
        pairs.into_iter().map(|(k, _)| k).collect()
    } else {
        return out;
    };
    for (date, v) in dates.iter().zip(values) {
        // (#943) `get`, not `[..4]`: a fourth byte inside a multi-byte char panicked the slice
        if let (Some(Ok(year)), Some(rate)) = (date.get(..4).map(|y| y.parse::<i32>()), v.as_f64())
        {
            // (2026-12-20) A year-over-year rate computed off a non-negative price index is
            // `(x/y - 1) * 100 >= -100`, and exactly -100 only when the current index reads as 0.
            // That is the feed's "no value" sentinel, not a rate: BPstat's PT CPI series now opens
            // at 1949-12-31 carrying -100.0, because there is no 1948 month to compare against.
            // Read as a rate it failed the drift net's (-20, 50) plausibility band in
            // `inflation_pt_parses` and would have shown 1949 as -100% inflation on screen.
            // Dropping the sentinel keeps the band honest - a real drift still lands inside it and
            // still fails, which is what the net is for. Non-finite values go for the same reason.
            if !rate.is_finite() || rate <= -100.0 {
                continue;
            }
            out.insert(year, rate); // ascending -> later month of a year wins
        }
    }
    out
}

/// Closes whose date >= last_date - days (ascending input). [] if empty.
pub fn slice_since(dates: &[NaiveDate], closes: &[f64], days: i64) -> Vec<f64> {
    if dates.is_empty() {
        return Vec::new();
    }
    let cutoff = *dates.last().expect("dates non-empty: dates.is_empty() guarded above") - Duration::days(days);
    dates.iter()
        .zip(closes)
        .filter(|(d, _)| **d >= cutoff)
        .map(|(_, c)| *c)
        .collect()
}

/// Last close with date <= target (ascending input). None if before history.
pub fn asof(dates: &[NaiveDate], closes: &[f64], target: NaiveDate) -> Option<f64> {
    let mut res = None;
    for (d, c) in dates.iter().zip(closes) {
        if *d <= target {
            res = Some(*c);
        } else {
            break;
        }
    }
    res
}

/// Average close within ±`half` days of `target` — a smoothed anchor so one outlier day (a spike
/// or gap landing exactly on the horizon date) doesn't skew a long-horizon % change. None if no
/// close falls in the window.
pub fn asof_avg(dates: &[NaiveDate], closes: &[f64], target: NaiveDate, half: i64) -> Option<f64> {
    let (lo, hi) = (target - Duration::days(half), target + Duration::days(half));
    let vals: Vec<f64> =
        dates.iter().zip(closes).filter(|(d, _)| **d >= lo && **d <= hi).map(|(_, c)| *c).collect();
    if vals.is_empty() {
        return None;
    }
    Some(vals.iter().sum::<f64>() / vals.len() as f64)
}

/// (#1488) The cadence-honest anchor of a leg that ends on the last bar: the mean close within ±`half` days of
/// `target` over every bar but the last, else the last bar on or before `target` (never the last bar itself) when it
/// lies within `max(half, 5)` days of it, else None. (#188) named the defect this closes: on monthly history the
/// shipped anchor reads a 1D leg off a bar a month before its target (a month's move under a day's label) and a 1W
/// leg off the endpoint bar itself (0 %), so 1D, 1W and 1M can fall onto one bar. Here those legs read None. On
/// daily history a leg reads as `asof_avg` / `asof` did, unless its window reached the endpoint (the default 1W and
/// 1M halves do; the endpoint is then left out of its own anchor) or a 1D leg spans a closure of more than five days.
pub fn anchor_strict(dates: &[NaiveDate], closes: &[f64], target: NaiveDate, half: i64) -> Option<f64> {
    let n = dates.len().min(closes.len()).checked_sub(1)?;
    let (d, c) = (&dates[..n], &closes[..n]);
    if half > 0 {
        if let Some(v) = asof_avg(d, c, target, half) {
            return Some(v);
        }
    }
    let i = d.partition_point(|x| *x <= target).checked_sub(1)?;
    ((target - d[i]).num_days() <= half.max(5)).then_some(c[i])
}

/// (#1512) The long monthly chart with its last month as the walk reads a month: one bar, on the month's first day.
/// Yahoo serves the month in progress twice in a monthly chart, as its own bar (stamped the 1st) and as a live bar
/// stamped with the last trade's time ((#843)), market open or not, and `fetch` may serve the chart from its 7-day
/// cache. Read as served, the walk's view of a name on the page ((#1484)'s W, the fields (#1509) serves) counted
/// that month twice in its 5-bar endpoint, anchored every leg on the quote's day where a cutoff anchors on the 1st,
/// and priced the name where the cache left it. Here the chart's last month keeps one bar, its last close under the
/// month's first day, and every month from that one on then closes where `ddates`/`dcloses` (the page's daily chart
/// of this run, ascending as `parse_chart` returns it) last closed in it: a month that began after the cache was
/// written gets its own bar. The daily chart is read only when the two charts price one share: its close on the
/// monthly chart's last day must sit within 0.67 to 1.5 of that chart's last close ((#1476)'s band), so a split the
/// cached chart has not seen leaves the tail as cached. A chart under two bars, or whose last month opens under 20
/// days after the bar before it (not monthly at its tail, as a `range=max` chart is), is returned as served.
pub fn walk_bars(mdates: &[NaiveDate], mcloses: &[f64], ddates: &[NaiveDate], dcloses: &[f64]) -> (Vec<NaiveDate>, Vec<f64>) {
    let n = mdates.len().min(mcloses.len());
    let (mut dates, mut closes) = (mdates[..n].to_vec(), mcloses[..n].to_vec());
    let first_day = |d: NaiveDate| NaiveDate::from_ymd_opt(d.year(), d.month(), 1).unwrap_or(d);
    if n < 2 {
        return (dates, closes);
    }
    // the last month's first bar: the bar before the last one when the two share a month
    let k = if first_day(dates[n - 1]) == first_day(dates[n - 2]) { n - 2 } else { n - 1 };
    if k == 0 || (dates[k] - dates[k - 1]).num_days() < 20 {
        return (dates, closes);
    }
    let (last_day, stamp, close) = (dates[n - 1], first_day(dates[n - 1]), closes[n - 1]);
    dates.truncate(k);
    closes.truncate(k);
    dates.push(stamp);
    closes.push(close);
    // one share on both charts: the daily close on (or last before) the monthly chart's last day against its last close
    let same_day = ddates.partition_point(|d| *d <= last_day).checked_sub(1).and_then(|i| dcloses.get(i));
    if !same_day.is_some_and(|d| (0.67..1.5).contains(&(close / d))) {
        return (dates, closes);
    }
    for (d, c) in ddates.iter().zip(dcloses).filter(|(d, _)| first_day(**d) >= stamp) {
        let month = first_day(*d);
        if dates.last() == Some(&month) {
            closes.pop();
        } else {
            dates.push(month);
        }
        closes.push(*c);
    }
    (dates, closes)
}

/// (#1502) The (#1484) census's walk view of a name: [`backtest_quote`] at the long monthly chart's last bar, at monthly
/// cadence on the walk's anchor map, and that chart's bars against the daily one ([`bar_check`]). None when the monthly
/// chart has no bar. A plain function so the suite reaches what `fetch::quote_one` builds only under `print_parity`.
/// (#1512) The view reads the chart through [`walk_bars`], its last month once and fresh off the daily chart; the bar
/// census reads the chart as served.
pub fn parity_walk_view(ticker: &str, mdates: &[NaiveDate], mcloses: &[f64], mdivs: &[(NaiveDate, f64)], ddates: &[NaiveDate], dcloses: &[f64]) -> Option<(Quote, BarCheck)> {
    let (wdates, wcloses) = walk_bars(mdates, mcloses, ddates, dcloses);
    let last = wcloses.len().checked_sub(1)?;
    Some((backtest_quote(ticker, &wdates, &wcloses, mdivs, last, 12, &BTreeMap::new()), bar_check(mdates, mcloses, ddates, dcloses)))
}

/// (#1502) The census's merged view: the page's own series at its last bar, at daily cadence on the walk's anchor map.
/// None when the series has no bar.
pub fn parity_merged_view(ticker: &str, dates: &[NaiveDate], closes: &[f64], divs: &[(NaiveDate, f64)]) -> Option<Quote> {
    let last = closes.len().checked_sub(1)?;
    Some(backtest_quote(ticker, dates, closes, divs, last, 252, &BTreeMap::new()))
}

/// (#1509) The page reads the walk's view of a name in place of its own, one switch per field group, in the order
/// [`crate::config::serve_walk`] returns them: [1Y with 6M, 5Y, the long average's two reads]. Each leg is
/// copied as the walk holds it, a missing one included, the way the (#1498) SPLIT copied it: into `perf`, and into
/// `perf_nominal` when the page scores on it.
// shortcut: the walk's legs are nominal and unconverted, so with a deflator `perf` holds them among real legs (only a
// run with `score_on_nominal` off reads those; it ships on), and the `perf` command prints their past close in the
// listing's currency ("123.45?"). Deflate and convert the served leg if either ever matters.
pub fn serve_walk(q: &mut Quote, walk: &Quote, on: [bool; 3]) {
    for (label, _) in [("6M", on[0]), ("1Y", on[0]), ("5Y", on[1])].into_iter().filter(|(_, o)| *o) {
        let i = HORIZONS.iter().position(|(l, _)| *l == label).expect("a horizon");
        let set = |legs: &mut Vec<Option<(String, f64)>>| {
            legs.resize(legs.len().max(HORIZONS.len()), None);
            legs[i] = walk.perf.get(i).cloned().flatten();
        };
        set(&mut q.perf);
        if !q.perf_nominal.is_empty() {
            set(&mut q.perf_nominal);
        }
    }
    if on[2] {
        (q.below_ma_pct, q.above_ma_pct) = (walk.below_ma_pct, walk.above_ma_pct);
    }
}

/// (#1484) The long monthly chart against the daily one: each monthly bar inside the daily window, the last (current)
/// month excepted, against the daily close of its month's last session, the last daily bar before the next monthly
/// bar. `off` counts gaps over 2 %; `worst` is the largest gap, monthly over daily in %, at `worst_at`. Yahoo stamps a
/// monthly bar on its month's first session and closes it on the last, so a healthy month reads 0.
pub fn bar_check(mdates: &[NaiveDate], mcloses: &[f64], ddates: &[NaiveDate], dcloses: &[f64]) -> BarCheck {
    let mut out = BarCheck::default();
    let Some(&first) = ddates.first() else {
        return out;
    };
    for (w, &m) in mdates.windows(2).zip(mcloses) {
        let Some(j) = ddates.partition_point(|d| *d < w[1]).checked_sub(1) else {
            continue;
        };
        let d = dcloses.get(j).copied().unwrap_or(0.0);
        if w[0] < first || ddates[j] < w[0] || m <= 0.0 || d <= 0.0 {
            continue;
        }
        let gap = (m / d - 1.0) * 100.0;
        out.checked += 1;
        out.off += usize::from(gap.abs() > 2.0);
        if gap.abs() > out.worst.abs() {
            (out.worst, out.worst_at) = (gap, Some(w[0]));
        }
    }
    out
}

/// (#327) Overlap a proxy pair must show before one series may donate its history to another.
/// 24 months so the verdict rests on two full years, not a lucky quarter.
pub const PROXY_MIN_MONTHS: usize = 24;
/// (#327) Same SHAPE: month-over-month moves must line up almost exactly. Two wrappers on one index
/// run ~1.00; anything tracking a different basket falls away long before this.
pub const PROXY_MIN_CORR: f64 = 0.99;
/// (#327) Same MAGNITUDE: cumulative overlap return within 3%. This is the leg correlation cannot do
/// — a 2x, inverse or currency-hedged twin correlates ~1.00 and compounds to a different number, and
/// (#319) already let a "Bull 2" ETP reach rank 5 off a shape-only judgement.
pub const PROXY_MAX_CUM_GAP: f64 = 0.03;

/// (#327) May `donor` donate its history to `own`? Both arguments are monthly returns (%) from
/// `monthly_returns_tail`, which resamples the live daily chart and the backtest's monthly slice
/// identically — so the two paths judge a pair by the same arithmetic rather than by two functions
/// happening to agree. Some(rho) only when ALL THREE legs hold: `PROXY_MIN_MONTHS` of overlap,
/// correlation >= `PROXY_MIN_CORR`, and cumulative returns within `PROXY_MAX_CUM_GAP`. None = refused,
/// and the caller keeps the plain series. Age, currency and "is it even a fund" are the caller's to
/// check: this function only answers whether the two moved as one.
pub fn proxy_corr(own: &[f64], donor: &[f64]) -> Option<f64> {
    let k = own.len().min(donor.len());
    if k < PROXY_MIN_MONTHS {
        return None;
    }
    let (a, b) = (&own[own.len() - k..], &donor[donor.len() - k..]);
    let rho = corr_tail(a, b)?;
    if rho < PROXY_MIN_CORR {
        return None;
    }
    let cum = |r: &[f64]| r.iter().fold(1.0, |acc, x| acc * (1.0 + x / 100.0));
    let (ca, cb) = (cum(a), cum(b));
    if ca <= 0.0 || cb <= 0.0 || (cb / ca - 1.0).abs() > PROXY_MAX_CUM_GAP {
        return None;
    }
    Some(rho)
}

/// (#327) Charge a fee gap against BORROWED years only. The donor is itself a fund, already net of
/// its own fees, so the honest charge is the DIFFERENCE (`own TER − donor TER`), not the young fund's
/// whole TER — and the difference is signed: a cheaper share class of the same index genuinely would
/// have kept more. Scales every close dated before `own_first` UP by `gap`%/yr compounded over the
/// distance back, which lowers the measured growth into `own_first` by exactly that gap. Bars from
/// `own_first` on are the listing's own and are never touched.
pub fn charge_ter_gap(dates: &[NaiveDate], closes: &mut [f64], own_first: NaiveDate, gap_pct: f64) {
    if gap_pct == 0.0 {
        return;
    }
    for (d, c) in dates.iter().zip(closes.iter_mut()) {
        if *d >= own_first {
            break; // spliced series is chronological: the borrowed head is done
        }
        let years = (own_first - *d).num_days() as f64 / 365.25;
        *c *= (1.0 + gap_pct / 100.0).powf(years);
    }
}

/// (#889) The signed fee gap a borrowed year is charged: this listing's TER minus the donor's. Either fee
/// unknown -> None, so nothing is charged rather than a guess. Lifted out of `quote_one` because the donor
/// fee comes from the process-wide BF_TER cell no test can set, so the subtraction there was never graded.
pub fn ter_gap(own: Option<f64>, donor: Option<f64>) -> Option<f64> {
    Some(own? - donor?)
}

/// Extend a young listing's series with a configured older twin's history (`history_proxy`):
/// rebase the proxy so its close as-of the listing's first bar equals the listing's first close,
/// prepend only proxy bars strictly BEFORE that first bar, then the listing's own series
/// unchanged. None when the proxy doesn't overlap the listing's start or a rebase anchor is
/// non-positive — a splice with no common bar would fabricate a level jump.
pub fn splice_history(
    own_dates: &[NaiveDate],
    own_closes: &[f64],
    proxy_dates: &[NaiveDate],
    proxy_closes: &[f64],
) -> Option<(Vec<NaiveDate>, Vec<f64>)> {
    let (&own_first_date, &own_first_close) = (own_dates.first()?, own_closes.first()?);
    let proxy_at_start = asof(proxy_dates, proxy_closes, own_first_date)?;
    if own_first_close <= 0.0 || proxy_at_start <= 0.0 {
        return None;
    }
    let factor = own_first_close / proxy_at_start;
    let keep = proxy_dates.iter().take_while(|d| **d < own_first_date).count();
    if keep == 0 {
        return None; // proxy adds nothing older -> caller keeps the plain series
    }
    let mut dates = proxy_dates[..keep].to_vec();
    let mut closes: Vec<f64> = proxy_closes[..keep].iter().map(|c| c * factor).collect();
    dates.extend_from_slice(own_dates);
    closes.extend_from_slice(own_closes);
    Some((dates, closes))
}

/// Built-in ±days averaging window for a horizon, by its calendar length. Smoothing the anchor
/// hides a single outlier day; the further back the horizon, the wider the window. 1D = exact (a
/// 1-day move is a single point). Overridable per-label in settings.yaml `anchor_windows`.
pub fn default_anchor_half(days: i64) -> i64 {
    match days {
        d if d >= 1825 => 365, // 5Y/10Y/20Y: ±12 months
        d if d >= 182 => 90,   // 6M/1Y: ±3 months
        d if d >= 30 => 30,    // 1M: ±30 days
        d if d >= 7 => 7,      // 1W: ±7 days
        _ => 0,                // 1D: exact day
    }
}

/// A nominal % gain converted to a REAL (inflation-adjusted) one: +50% over a span that saw +10%
/// cumulative inflation is only ~+36% in purchasing power. `cum_infl_pct` = cumulative inflation %
/// over the same span. real = (1+nominal) / (1+infl) − 1.
pub fn real_pct(nominal_pct: f64, cum_infl_pct: f64) -> f64 {
    ((1.0 + nominal_pct / 100.0) / (1.0 + cum_infl_pct / 100.0) - 1.0) * 100.0
}

/// (past_price_eur_str, pct_change) or None for each HORIZON, in HORIZONS order. `windows` maps a
/// horizon label to a ±days averaging window, overriding `default_anchor_half`; missing = default.
/// `infl` = Some(year->YoY% series, e.g. EU HICP) to show inflation-adjusted returns on horizons
/// >=1Y (deflated by the real cumulative inflation over each horizon), or None for raw nominal %.
pub fn horizon_changes(dates: &[NaiveDate], closes: &[f64], rate: Option<f64>, windows: &BTreeMap<String, i64>, infl: Option<&BTreeMap<i32, f64>>) -> Vec<Option<(String, f64)>> {
    horizon_changes_with(dates, closes, rate, windows, infl, crate::config::anchor_cadence_aware())
}

/// [`horizon_changes`] with (#1488)'s switch passed in, so a unit test can set what the process-once accessor
/// cannot. `cadence` on: every leg's anchor is [`anchor_strict`]'s, which reads only bars before the last one and
/// reads None where the bar spacing cannot measure the leg. Off: every leg reads exactly as before.
pub fn horizon_changes_with(
    dates: &[NaiveDate],
    closes: &[f64],
    rate: Option<f64>,
    windows: &BTreeMap<String, i64>,
    infl: Option<&BTreeMap<i32, f64>>,
    cadence: bool,
) -> Vec<Option<(String, f64)>> {
    // (#18) two endpoints: the LONG legs (>=1Y — the CAGR/rank inputs) use the smoothed measurement
    // endpoint; the SHORT legs (1D/1W/1M, incl. the 1M-knife gate) keep the true last close — a
    // months-wide average would make "this month's move" meaningless as both a gate and a display.
    let cur_smooth = measure_endpoint(closes);
    let cur_raw = *closes.last().expect("closes non-empty: callers pass a fetched chart (quote_one guards !closes.is_empty(), fetch.rs)");
    let last = *dates.last().expect("dates non-empty: parallel to closes (same fetched chart)");
    let first = *dates.first().expect("dates non-empty: parallel to closes (same fetched chart)");
    HORIZONS
        .iter()
        .map(|(label, days)| {
            let cur = if *days >= 365 { cur_smooth } else { cur_raw };
            let target = last - Duration::days(*days);
            // (H-cov) the series must actually REACH this horizon. `asof` alone would return None here,
            // but `asof_avg` below averages [target ± half] and SUCCEEDS when the series merely STARTS
            // inside that window — handing back the name's earliest bars under a label they never
            // earned. That made every leg fabricable over a band `half` wide: a 4y fund printed a "5Y"
            // (±365 on 1825), a 7-month listing printed a "1Y" (±182 on 365). Not cosmetic — these legs
            // feed `long_leg`'s CAGR, the 5Y+ gate, `spy_premium` and `twin_groups`.
            // 31d of slack, not 0: history older than the ~10y daily window is MONTHLY (fetch.rs), so an
            // exact test would blank an old name's 20Y leg over bar PLACEMENT rather than missing data.
            if first > target + Duration::days(31) {
                return None;
            }
            let half = windows.get(*label).copied().unwrap_or_else(|| default_anchor_half(*days));
            let past = if cadence {
                anchor_strict(dates, closes, target, half) // (#1488)
            } else if half > 0 {
                asof_avg(dates, closes, target, half).or_else(|| asof(dates, closes, target))
            } else {
                asof(dates, closes, target)
            };
            match past {
                None => None,
                Some(0.0) => None,
                Some(p) => {
                    let eur = match rate {
                        Some(r) => format!("€{}", fmt_money2(p * r)),
                        None => format!("{}?", fmt_money2(p)),
                    };
                    let mut pct = (cur - p) / p * 100.0;
                    // inflation-adjust the longer horizons only (>=1Y); short ones are noise. Deflate
                    // by the ACTUAL cumulative inflation over that many years (compounded YoY series).
                    if let Some(series) = infl {
                        if *days >= 365 {
                            if let Some(cum) = inflation_compounded(series, (*days / 365) as usize) {
                                pct = real_pct(pct, cum);
                            }
                        }
                    }
                    Some((eur, pct))
                }
            }
        })
        .collect()
}

/// % change vs `bars` hourly bars ago (index-based, NOT wall-clock). Counting trading bars
/// ignores overnight/weekend gaps, so it always resolves when enough bars exist — for a stock
/// "N bars ago" is the last N *trading* hours (may span a close); for 24/7 crypto it's real
/// wall-clock hours. None if fewer than `bars`+1 closes. A ratio, so FX-agnostic.
pub fn intraday_pct(closes: &[f64], bars: usize) -> Option<f64> {
    let len = closes.len();
    if len <= bars {
        return None;
    }
    let cur = *closes.last()?;
    let past = closes[len - 1 - bars];
    if past == 0.0 {
        return None;
    }
    Some((cur - past) / past * 100.0)
}

/// Pearson correlation of two equal-length series. None if <2 points, length mismatch, or either
/// series has zero variance (a flat series has no correlation to anything).
pub fn pearson(xs: &[f64], ys: &[f64]) -> Option<f64> {
    let n = xs.len();
    if n < 2 || n != ys.len() {
        return None;
    }
    let nf = n as f64;
    let (mx, my) = (xs.iter().sum::<f64>() / nf, ys.iter().sum::<f64>() / nf);
    let (mut sxy, mut sxx, mut syy) = (0.0, 0.0, 0.0);
    for (x, y) in xs.iter().zip(ys) {
        let (dx, dy) = (x - mx, y - my);
        sxy += dx * dy;
        sxx += dx * dx;
        syy += dy * dy;
    }
    if sxx <= 0.0 || syy <= 0.0 {
        return None;
    }
    Some(sxy / (sxx * syy).sqrt())
}

/// Spearman rank correlation = Pearson on the fractional ranks. Robust to the wild magnitude outliers
/// a few crypto names inject (it measures monotone agreement, not size). None if <2 points.
pub fn spearman(xs: &[f64], ys: &[f64]) -> Option<f64> {
    pearson(&ranks(xs), &ranks(ys))
}

/// Fractional ranks (1-based; tied values share the average of their ranks), in original order.
/// note: O(n log n) sort + linear tie-merge; fine for the backtest's handful-to-hundreds of names.
///
/// `pub(crate)` for its other user in `picks`.
///
/// (#815) `total_cmp`, not `partial_cmp` mapped to Equal: a NaN that compares Equal to everything is not
/// a total order, and the std sort may panic on one. Non-NaN ranks are unchanged, since ties still merge on `==`.
pub(crate) fn ranks(v: &[f64]) -> Vec<f64> {
    let mut idx: Vec<usize> = (0..v.len()).collect();
    idx.sort_by(|&a, &b| v[a].total_cmp(&v[b]));
    let mut r = vec![0.0; v.len()];
    let mut i = 0;
    while i < idx.len() {
        let mut j = i;
        while j + 1 < idx.len() && v[idx[j + 1]] == v[idx[i]] {
            j += 1; // group of ties [i..=j]
        }
        let avg = (i + j) as f64 / 2.0 + 1.0; // mean of the 1-based ranks (i+1)..=(j+1)
        for k in i..=j {
            r[idx[k]] = avg;
        }
        i = j + 1;
    }
    r
}

/// One filed fundamentals statement, point-in-time. `filed` = FMP `filingDate` (when the numbers
/// became PUBLIC), deliberately NOT the period-end `date` — joining on period-end would let the
/// backtest read a quarter before it was reported (look-ahead bias). Every ratio is Option: a factor
/// the free tier can't source (roic/debt = premium-gated) stays None and scores NEUTRAL, never zero.
/// revenue/margins/eps come from the free `stable/income-statement`; the rest await a paid tier.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)] // (#707) the Eulerpool rows cache as FundRows
pub struct FundRow {
    pub filed: NaiveDate,
    pub financial: bool,               // (#478) a bank or insurer line filed within 2y of this period: EBIT-type ratios mean nothing here
    pub period_end: NaiveDate,         // fiscal period end (FMP `date`). `report` groups quarters by it and `fund_factors` (#676) steps back a fiscal year by it. The as-of join (`fund_as_of`) still keys on `filed`, reading this only to order two rows filed the same day (#673), and `fund_factors` reads a row only once it is filed by the cutoff, so it can't leak look-ahead into the backtest
    pub revenue: Option<f64>,
    pub gross_margin: Option<f64>,    // % = grossProfit/revenue
    pub op_margin: Option<f64>,       // % = operatingIncome/revenue
    pub net_margin: Option<f64>,      // % = netIncome/revenue
    pub pretax_margin: Option<f64>,   // (#426) % = pretax income (continuing ops)/revenue. SEC only; `core_factor`'s input
    pub eps: Option<f64>,
    pub shares: Option<f64>,          // diluted weighted-avg shares outstanding — DISPLAY-ONLY (buyback column); None on the free tier / when the source omits it
    // The PRIOR fiscal year's eps/shares AS THE SAME FILING STATED THEM — the year-over-year
    // denominators. NOT the previous row's `eps`/`shares`: those come from their own original filing,
    // on whatever share basis was current THEN, so dividing across them straddles every split and
    // restatement (TPL's 3-for-1s turned +6.0% real EPS growth into -64.7%). A 10-K prints its
    // comparatives on today's basis, so these two compare like with like by construction, and the gap
    // between `shares` and `prior_shares` is real issuance rather than a unit change. None when the
    // filing carried no comparative (first year of coverage) or on the FMP path -> callers fall back.
    pub prior_eps: Option<f64>,
    pub prior_shares: Option<f64>,
    pub roe: Option<f64>,             // % — PREMIUM (key-metrics/ratios), None on free tier
    pub roa: Option<f64>,             // % = netIncome/totalAssets — SEC-computed. The ROE FALLBACK: assets can't go negative, so a buyback-shrunk filer (HCA, HLT) still has a meaningful quality level. None on the FMP path. Resolved with roe by `quality_return`
    // (P3) TOTAL ASSETS, the denominator `roa` above already divides by and then throws away. Carried so
    // the asset BASE can be tracked over time, which is a different question from the return on it: a
    // filer can hold a flat ROA while doubling its balance sheet, and that expansion is the one thing
    // the growth lane rewards without ever pricing. Positive by construction -> a non-positive parse
    // artifact is dropped at the source rather than becoming a CAGR denominator.
    pub assets: Option<f64>,
    pub roic: Option<f64>,            // % — PREMIUM
    // (round 107) SURVIVAL levels, SEC-computed per 10-K (None on FMP free tier). All oriented
    // high = safer so factor ranks and reject-bottom gates read one direction.
    pub fcf_margin: Option<f64>,     // % = (op cash flow − capex) / revenue; negative = burning cash
    pub interest_cover: Option<f64>, // × = operating income / interest expense; low = one bad year from distress. None when no interest expense filed (debt-free reads NEUTRAL, not great)
    pub net_cash_rev: Option<f64>,   // % = (cash − debt) / revenue; negative = levered. Revenue-scaled (not EBITDA) so loss-makers stay defined instead of None-ing out of the gate
    // (EV/EBITDA probe) raw as-of LEVELS for the enterprise-value valuation factor. SEC-computed, None on
    // the FMP free tier. ebitda = operating income + D&A (BOTH required — a partial is garbage, so None if
    // either is missing). net_debt = total debt − cash (cash the anchor, missing debt reads 0 like
    // net_cash_rev). Combined with the as-of PRICE into ebitda_yield in the backtest loop (price-dependent,
    // exactly like earnings_yield — so no live currency skew).
    pub ebitda: Option<f64>,
    pub net_debt: Option<f64>,
    // (#703) net_debt's total debt leg alone. Some(0.0) = a filed 0, or no debt tag and no interest line;
    // None = unknown, the FMP and pre-facts23 rows included. INT-COV labels the first "no debt".
    pub debt: Option<f64>,
    // (#410) R&D and NET PAYOUT as % of revenue, like `fcf_margin`. SEC-computed, None on FMP. Payout is
    // dividends + buybacks − share issuance, so NEGATIVE = a net issuer, and that sign is kept.
    pub rnd_margin: Option<f64>,
    pub payout_margin: Option<f64>,
    // (#412) %, SEC-computed, None on FMP. The Beneish M-score's inputs, each the ratio one of its index
    // legs compares year over year: receivables, SG&A, SBC and operating cash flow (before capex) over
    // revenue; goodwill over assets; `soft_assets` = 100 − (current assets + net PP&E) over assets (AQI);
    // `dep_rate` = D&A over (D&A + net PP&E) (DEPI); `lev` = (current liabilities + long-term debt) over
    // assets (LVGI).
    pub rec_margin: Option<f64>,
    pub sga_margin: Option<f64>,
    pub sbc_margin: Option<f64>,
    pub ocf_margin: Option<f64>,
    pub gw_assets: Option<f64>,
    pub soft_assets: Option<f64>,
    pub dep_rate: Option<f64>,
    pub lev: Option<f64>,
    // (FX) the currency these MONEY lines are REPORTED in, straight off the XBRL unit key ("EUR" for a
    // 20-F filer like ASML, "USD" for a 10-K filer). None = unknown/FMP-sourced -> callers must assume
    // nothing. The margins/ROE above are ratios and cancel it, but anything joined to a PRICE
    // (earnings_yield / peg_yield / ebitda_yield / P/E) is only meaningful once BOTH sides sit in this
    // currency — a EUR EPS over a USD ADR close is the Item 16 trap, off by the whole FX rate.
    pub currency: Option<String>,
    pub cash_ttm: Option<CashTtm>, // (#545) the newest row only: see `CashTtm`
    pub ffo_margin: Option<f64>, // (#714) FFO ÷ revenue, %: net income + D&A + impairments - gains on sale
    pub sti: Option<f64>,        // (#714) short-term investments, as of period_end, reporting currency
    // (#784) this row with every line filed after `filed` dropped, kept only when one was. `full_from` is
    // the latest such line's filed date: from then on the full row was knowable. See `rows_at`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict: Option<Box<FundRow>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_from: Option<NaiveDate>,
    // (#785) the EPS line's and the share count's own filed dates, when later than `filed`: a late line
    // states the split and ADS basis of ITS day. None = filed with revenue. See `restate_for_splits`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eps_filed: Option<NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shares_filed: Option<NaiveDate>,
}

/// (#545) Operating cash flow and capex over the trailing twelve months, built from the newest 10-Q
/// (`fetch::cash_ttm`), plus the latest quarter alone. `filed` is that 10-Q's filing date, the
/// point-in-time guard in `fund_factors`. A filer with no newer 10-Q (or a 20-F filer) reads its FY lines.
/// Feeds the CAPEX/OCF column and the `growth_capex_ocf_*` penalty; reporting currency, raw units.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CashTtm {
    pub end: NaiveDate,
    pub filed: NaiveDate,
    pub ocf: f64,
    pub capex: f64,
    pub q_ocf: Option<f64>,
    pub q_capex: Option<f64>,
}

/// (#545) TTM capex as % of TTM operating cash flow; +inf when OCF <= 0 (every capex dollar is funded
/// from elsewhere). One definition for the CAPEX/OCF cell and the penalty.
pub fn capex_ocf(c: &CashTtm) -> f64 {
    if c.ocf > 0.0 { c.capex / c.ocf * 100.0 } else { f64::INFINITY }
}

/// Negated sample standard deviation, the stability factors' shared arithmetic. ≥3 values or None:
/// two points are a line, not a dispersion.
fn neg_sample_std(vals: &[f64]) -> Option<f64> {
    (vals.len() >= 3).then(|| {
        let n = vals.len() as f64;
        let mean = vals.iter().sum::<f64>() / n;
        -(vals.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt()
    })
}

/// (#522) The middle value, the mean of the two middle ones on an even count; None when empty.
pub fn median(mut v: Vec<f64>) -> Option<f64> {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    (n > 0).then(|| if n.is_multiple_of(2) { (v[n / 2 - 1] + v[n / 2]) / 2.0 } else { v[n / 2] })
}

/// As-of (point-in-time) join: the latest statement that was already FILED on or before `cutoff`.
/// THE look-ahead guard for the fundamentals backtest — at a given cutoff a strategy could only have
/// seen filings public by then. `None` if nothing was filed yet. O(n), order-independent (FMP returns
/// newest-first; don't assume it). As-of growth/trend take this row as `now` and find the older ones by
/// fiscal period (`fund_factors`' `back(k)`, #676); stepping the cutoff back by FILING date drifts a year.
pub fn fund_as_of(rows: &[FundRow], cutoff: NaiveDate) -> Option<&FundRow> {
    // (#673) `max_by_key` keeps the LAST maximum, so two rows sharing a filing date (a first XBRL 10-K
    // carries the year before) answered by slice order; the newest `period_end` now breaks that tie.
    rows.iter().filter(|r| r.filed <= cutoff).max_by_key(|r| (r.filed, r.period_end))
}

/// As-of fundamental factors derived from filed statements at a cutoff — the backtest's fundamental
/// lane scores each STANDALONE against the forward return. All Option: None when the as-of history is
/// too short to span the lookback, or the source field is premium-gated (roic/debt never populate on
/// the free tier). Growth in %/yr, margins in %, trend/accel in points.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct FundFactors {
    pub rev_cagr: Option<f64>,     // revenue CAGR over the lookback (proven top-line compounding)
    pub rev_accel: Option<f64>,    // last-1y revenue growth minus that long CAGR (top-line accelerating)
    pub fcf_cagr: Option<f64>,     // (#484) free-cash-flow CAGR over the lookback, both ends positive. Display only
    // (#505) DISPLAY ONLY, (rate, span in years): a filer with under `yrs` years filed reads rev_cagr and
    // fcf_cagr off its oldest row 2+ years back instead, over that span. The scored rev_cagr stays None.
    pub rev_cagr_short: Option<(f64, f64)>,
    pub fcf_cagr_short: Option<(f64, f64)>,
    // (#702) DISPLAY ONLY: no rate CAN exist, so REV-5Y, FCF-5Y and the FAIR family print "—", not n/a. True
    // when no row sits 2+ years back (under 2 years filed), or the base row the rate divides by filed a
    // figure at or below 0 (RIVN's zero-revenue start, COHR's old-end burn). A base row with NO figure is
    // a tag gap and stays false.
    #[serde(default)]
    pub rev_dash: bool,
    #[serde(default)]
    pub fcf_dash: bool,
    pub gross_margin: Option<f64>, // current gross margin level (pricing power / moat)
    pub op_margin: Option<f64>,    // current operating margin level (operating efficiency)
    pub margin_trend: Option<f64>, // op-margin now minus ~1y ago (margin expanding = strengthening)
    pub eps_growth: Option<f64>,   // EPS CAGR over the lookback (bottom-line compounding; both ends must be +)
    // The three columns `report`/`screen` actually PRINT (REV-YoY, EPS-YoY, NET%), exposed as factors
    // so the sweep can price them. Until now none of the three was probeable: `rev_yoy` was computed
    // and thrown away inside `rev_accel`, `eps_yoy` did not exist (only the multi-year `eps_growth`),
    // and `net_margin` was never carried at all — `op_margin` was the only margin LEVEL ever measured.
    // All three are 1-row or 2-row reads, so they populate far earlier in the sample than the
    // `yrs`-lookback factors above, which need a filing `yrs` years before the cutoff.
    pub rev_yoy: Option<f64>,      // last-1y revenue growth, % (the REV-YoY column) — `rev_accel`'s fast leg
    pub eps_yoy: Option<f64>,      // last-1y EPS growth, % (the EPS-YoY column), off the row's OWN same-filing comparative -> split-proof
    pub net_margin: Option<f64>,   // current net margin level, % (the NET% column). Distinct from op_margin: below-the-line items (tax, interest, one-offs) live only here
    pub roe: Option<f64>,          // as-of return-on-equity level, % (quality of capital). SEC feed computes it per row (NetIncome ÷ StockholdersEquity); FMP free tier leaves it None. RAW — sweep-only; the SCORE reads `quality` below
    pub quality: Option<f64>,      // as-of return-on-capital level, % — `quality_return(roe, roa, net_margin)`: ROE when equity is a credible denominator (positive, and over 1/20th of assets), else ROA. THE field the live screen and the backtest both score, so neither can drift from the other's definition
    // (#43) return on INVESTED capital, pre-tax — `roic_return`, derived from levels already cached. The
    // leverage-free cousin of `quality` above: ROE divides by equity alone, this divides by equity + net
    // debt, which is the return a 20-year hold actually compounds at. UNSCORED so far — exposed only so
    // `growth_fund_extra` can price it; `quality` keeps its measured weight untouched until it earns one.
    // NOT `FundRow::roic` (premium, never populated) — see the fn's doc for why they must not be mixed.
    pub roic: Option<f64>,
    // (#478) the as-of row's bank/insurer mark: the page prints — for its EBIT-type cells. Display only.
    #[serde(default)]
    pub financial: bool,
    pub insider_net_buys_90d: Option<f64>, // (Item 4) open-market buys minus sales (Form 4 P−S) in the 90d before the cutoff; populated only under `backtest … insider`, derived in the backtest loop (not here — needs SEC, not FMP)
    pub eps_ttm: Option<f64>,      // (Item 19) the as-of EPS level (not a growth) — the numerator for earnings_yield
    pub core_factor: Option<f64>,  // (#426) the as-of row's `core_factor`: the share of its GAAP EPS that `eps_ttm` kept (1 = clean)
    pub earnings_yield: Option<f64>, // (Item 19) EPS ÷ as-of price, % (valuation level, high = cheap). Set in the backtest loop from the native as-of close; the live path (`fetch::enrich_fund_factor`) fills it for every priced name from the native close, converted to the statements' currency. (#1345) `ey_pct` ranks it live
    // (EV/EBITDA probe) capital-structure-neutral value cousin of earnings_yield. The three as-of LEVELS
    // are price-free (set here from the latest filed row); ebitda_yield itself is EBITDA ÷ enterprise value
    // (EV = shares·price + net_debt), so it needs the as-of price -> filled in the backtest loop like
    // earnings_yield, left None by the live path. Distinct from earnings_yield because EV folds in leverage
    // (the one axis EPS/price misses).
    pub ebitda_ttm: Option<f64>,     // (EV/EBITDA) as-of EBITDA level = operating income + D&A
    pub shares_ttm: Option<f64>,     // (EV/EBITDA) as-of diluted share count — the market-cap leg of EV
    pub net_debt: Option<f64>,       // (EV/EBITDA) as-of net debt (total debt − cash) — the leverage leg of EV
    pub debt: Option<f64>,           // (#703) as-of total debt, net_debt's own leg: Some(0.0) = debt-free
    pub ebitda_yield: Option<f64>,   // (EV/EBITDA) EBITDA ÷ EV, % (high = cheap). PROBE-ONLY, None live (price skew, same as earnings_yield)
    pub peg_yield: Option<f64>,      // (PEG) 1/PEG = earnings_yield · as-of CAGR (high = cheap-for-its-growth). THE LIVE RANKING TILT since 2026-07-25 (`growth_fund_factor`); filled from the NATIVE close in both the backtest loop and the live enrich, so train and serve share one definition
    pub buyback_yield: Option<f64>, // as-of net share-count change over the last year, sign-flipped (+ = shrinking share count = buying back). Fully as-of from the FundRows (no price needed), unlike earnings_yield — so it populates in both the backtest AND the live enrich
    // (round 107) as-of SURVIVAL levels straight off the latest filed row (like op_margin/roe) —
    // price-free, so they populate in both the backtest and the live enrich. High = safer.
    pub fcf_margin: Option<f64>,     // % (op cash flow − capex) / revenue
    pub interest_cover: Option<f64>, // × operating income / interest expense
    pub net_cash_rev: Option<f64>,   // % (cash − debt) / revenue
    // (round 109) the cyclical detector: NEGATED sample stddev of net_margin across the as-of
    // lookback rows (higher = stabler). Margin LEVEL and 1y TREND are swept elsewhere; the
    // dispersion is what a peak-cycle name (fertilizer, refiner) hides behind a good level.
    pub margin_stability: Option<f64>,
    // (P2) ACCRUAL GAP: how much of the as-of EPS is NOT backed by cash, NEGATED so high = safer,
    // the same orientation the round-107 levels above carry. Accounting earnings and cash earnings
    // diverge for ordinary reasons (working capital, a build year) and for one bad one — an income
    // statement being managed — and the lane has no other term that can tell a cash profit from a
    // booked one. DERIVED from levels already on the row, so it costs no fetch. None whenever any leg
    // is missing, which on the FMP free tier is always (fcf_margin never populates there).
    pub accrual_gap: Option<f64>,
    // (P3) ASSET GROWTH over the same `yrs` lookback `rev_cagr` uses, NEGATED so high = safer, like
    // every other survival-shaped factor here. The asset-growth anomaly is that the fastest balance-sheet
    // expanders underperform — acquisitions, capex booms and equity raises all land here — and this lane
    // currently has no term that can see it: `rev_cagr` and `rev_accel` reward the growth, and nothing
    // asks what it cost to buy. Correlated with `rev_accel` by construction, so the two must be read
    // together rather than summed.
    pub asset_growth: Option<f64>,
    // (#405) GROSS PROFITABILITY (Novy-Marx 2013): gross profit ÷ total assets, %, off the same as-of row.
    // `gross_margin` above divides the SAME gross profit by revenue instead, and reads backwards in the
    // (#165) table; the asset denominator is the one the paper says pays alongside value. Measured by the
    // AUC table, weighted nowhere. None when any leg is missing or assets are not positive, never 0.
    pub gp_assets: Option<f64>,
    // (#407) CASH-BASED PROFITABILITY (Ball-Gerakos-Linnainmaa-Nikolaev 2016), proxied: free cash flow ÷
    // total assets, %, off the as-of row (`fcf_margin` · revenue ÷ assets). The paper's measure is pre-capex
    // with R&D added back; the rows carry neither operating cash flow nor R&D alone, so this is the
    // post-capex cut. Measured by the AUC table, weighted nowhere. None on a missing leg or assets <= 0.
    pub cf_assets: Option<f64>,
    // (#411) NET OPERATING ASSETS (Hirshleifer-Hou-Teoh-Zhang 2004): (net debt + book equity) ÷ total assets,
    // %, NEGATED so high = lean, the `asset_growth` orientation. Operating assets bloated past cash is accounting
    // profit that ran ahead of cash, and the paper finds it predicts low returns for 3+ years. Book is
    // `book_ttm`'s own derivation; fetch reads missing debt as 0, so a debt-free filer is −(book − cash), not
    // None. shortcut: current assets, not the paper's lagged base; lag it if this ever ships. None on a
    // missing leg or a non-finite result (roe 0, assets 0). Measured by the AUC table, weighted nowhere.
    pub noa: Option<f64>,
    // (#411) OPERATING LEVERAGE (Novy-Marx 2011): operating costs ÷ total assets, %, costs = revenue −
    // operating income (COGS + SG&A + R&D + D&A, Compustat's XSGA scope). A risk premium, so the prior is
    // high = higher return. None on a missing leg or assets <= 0. Measured by the AUC table, weighted nowhere.
    pub op_leverage: Option<f64>,
    // (#412) Beneish-Lee-Nichols (FAJ 2013): a high M-score (`beneish_m`, as-of row vs a year earlier)
    // predicts low returns. NEGATED so high = clean. `sbc` = −stock-based comp ÷ revenue, %, the dilution
    // GAAP earnings understate; `goodwill` = −goodwill ÷ assets, %, the serial-acquirer flag. All three are
    // measured by the AUC table and weighted nowhere.
    pub mscore: Option<f64>,
    pub sbc: Option<f64>,
    pub goodwill: Option<f64>,
    // (#413) intangible capital, SG&A (and R&D) accumulated by `capital_stock`. `org_cap` = organization
    // capital (δ 0.15 over SG&A) ÷ assets, % (Eisfeldt-Papanikolaou, JF 2013). `int_book_ttm` = book −
    // goodwill + the intangible stock (δ 0.20 over SG&A + R&D), reporting currency, the numerator the
    // backtest prices into `int_yield` (Eisfeldt-Kim-Papanikolaou, CFR 2022). PROBE-ONLY: measured by the
    // AUC table, weighted nowhere, and `int_yield` is None live.
    pub org_cap: Option<f64>,
    pub int_book_ttm: Option<f64>,
    pub int_yield: Option<f64>,
    // (#407) SALES-GROWTH STABILITY (Mohanram 2005, G-score signal G5): −sample std of year-over-year
    // revenue growth, points, over the last `yrs`+1 as-of rows. Only row pairs ~1y apart count, so a
    // skipped fiscal year never reads as a doubled rate and quarterly (FMP) rows read None. ≥3 growth
    // values or None. The growth-stock screen's own stability term, which `margin_stability` is not.
    pub rev_stability: Option<f64>,
    // (#408) VALUE FAMILY, the two members the table never measured (O'Shaughnessy's FCF/EV and
    // sales/EV; LSV 1994 sales/price). Levels come off the as-of row like `ebitda_ttm`; the yields and
    // the composite need a price, so `fund_factors` leaves them None and the backtest fills them.
    pub fcf_ttm: Option<f64>,        // (#408) as-of FCF level = fcf_margin · revenue ÷ 100, reporting currency
    pub revenue_ttm: Option<f64>,    // (#408) as-of revenue level, reporting currency
    pub fcf_ev_yield: Option<f64>,   // (#408) FCF ÷ EV, % (high = cheap). PROBE-ONLY, None live (price skew)
    pub sales_ev_yield: Option<f64>, // (#408) revenue ÷ EV, % (high = cheap). PROBE-ONLY, None live
    // (#408) O'Shaughnessy value composite: mean same-date percentile (0-100) of earnings, EBITDA, FCF
    // and sales yields, ≥2 legs present. Needs the whole date's cohort, so only the backtest stamps it.
    pub value_composite: Option<f64>,
    // (#409) SIZE AND BOOK-TO-MARKET, the last two literature factors the cached rows can build.
    // Book equity is exact: `roe` and `net_margin` divide the SAME net-income tag, so eq = nm·rev/roe.
    pub book_ttm: Option<f64>,       // (#409) as-of book equity level, reporting currency; None unless finite
    pub book_yield: Option<f64>,     // (#409) book ÷ market cap, % (high = cheap). PROBE-ONLY, None live
    pub mcap: Option<f64>,           // (#409) as-of market cap, TRADING currency. Backtest fills
    pub small_pct: Option<f64>,      // (#409) same-date percentile of mcap, 0-100, high = SMALL. Backtest stamps
    pub ey_pct: Option<f64>,         // (#1341) same-date percentile of earnings_yield, 0-100, high = cheap. Backtest stamps
    pub mom61_pct: Option<f64>,      // (#1348) same-date percentile of the 6-1 return, 0-100, high = winner. Backtest stamps
    pub rnd_pct: Option<f64>,        // (#1351) same-date percentile of rnd_yield, 0-100, high = R&D-rich. Backtest stamps
    // (#410) R&D ÷ market cap (Chan-Lakonishok-Sougiannis 2001) and net payout yield (Boudoukh et al.
    // 2007). Levels off the as-of row like `fcf_ttm`; the yields need a price, so the backtest fills them.
    pub rnd_ttm: Option<f64>,        // (#410) as-of R&D level, reporting currency
    pub payout_ttm: Option<f64>,     // (#410) as-of net payout level, reporting currency; negative = net issuer
    pub rnd_yield: Option<f64>,      // (#410) R&D ÷ market cap, % (high = R&D-rich). PROBE-ONLY, None live
    pub payout_yield: Option<f64>,   // (#410) net payout ÷ market cap, %, sign kept. PROBE-ONLY, None live
    // (#532) Arnott et al. 2026 "Fundamental Growth" / Eberhart-Maxwell-Siddique 2004: the 3y change in R&D
    // over the revenue 3y back, % (high = R&D growing). Two as-of rows, no price, so it fills live too. PROBE-ONLY
    pub rnd_growth: Option<f64>,
    // (#416) THE PEG GROWTH TERM, MEASURED THREE OTHER WAYS. The shipped `peg_yield` multiplies by a PRICE
    // CAGR, so a re-rating counts as growth. All three need a price, so the backtest fills them; the
    // live enrich stamps the two CANDIDATEs for the (#415) shadow only, weighted nowhere.
    pub lynch_yield: Option<f64>,    // (#416) earnings_yield · chained EPS CAGR (Lynch's PEG). Shadow only
    pub sgr_yield: Option<f64>,      // (#416) earnings_yield · `sgr_pct` (sustainable growth). Shadow only
    // (#523) the FAIR family as factors, %: FAIR ÷ price (ranks like MOS%), the same on owner earnings
    // (MOS-OE%), and the 3y-median FCF ÷ cap (IMPL-G is monotone in it). `picks::stamp_fair_yields` fills
    // all three, backtest and live alike. Shadow only, weighted nowhere.
    pub fair_yield: Option<f64>,
    pub oe_fair_yield: Option<f64>,
    pub fcf_cap_yield: Option<f64>,
    // (#531) Ibbotson et al. 2013 popularity: minus a year's shares traded over the as-of share count
    // (high = UNPOPULAR). Needs the price series' volume, so only the backtest fills it. PROBE-ONLY
    pub low_turnover: Option<f64>,
    // (#533) Wang 2019 (JFE 133(2)) receivables days NEGATED: −receivables ÷ revenue × 365 (high = collects
    // fast). `fund_factors` fills it raw; the backtest's same-date pass demeans it within the sector. PROBE-ONLY
    pub low_dro: Option<f64>,
    // (#549) capex ÷ operating cash flow NEGATED, % (high = capital-light: NVDA's ~5% reads −5). The ANNUAL
    // twin of (#545)'s TTM CAPEX/OCF column, raw, so its AUC grades a boost or that column's penalty. PROBE-ONLY
    pub capex_light: Option<f64>,
    // (#1278) three AUC-table rows, weighted nowhere. `share_iss_5y`: minus the 5y diluted share count
    // CAGR, % (high = the count shrank). `netdebt_assets`: minus net debt over assets, % (high = net
    // cash). `eps_streak`: the run of fiscal years whose EPS beat the year before, newest first, capped at 8
    pub share_iss_5y: Option<f64>,
    pub netdebt_assets: Option<f64>,
    pub eps_streak: Option<f64>,
    // (#1287) two AUC-table rows, weighted nowhere. `underdep`: Peddireddy 2021 under-depreciation, minus
    // the 3y cumulative D&A over 3y revenue, %; `fund_factors` fills it raw and the backtest's same-date
    // pass demeans it within the sector, so it reads sector median rate minus own rate (high = the name
    // depreciates slower than its sector, the paper's overstated earnings). `cgo`: Grinblatt-Han 2005
    // capital-gains overhang, % of price over the turnover-weighted 5y reference price; needs the volume
    // series, so only the backtest fills it. Both PROBE-ONLY: live reads raw `underdep` and no `cgo`
    pub underdep: Option<f64>,
    pub cgo: Option<f64>,
    // (#1290) two more AUC-table rows, weighted nowhere. `ocf_at_chg`: operating cash flow over assets
    // now minus a fiscal year ago, points (high = the cash return on assets rose). `capex_abn`: this
    // year's capex over revenue against its mean over the 3 fiscal years before, minus 1, % (high = the
    // name invests above its own habit). Both off the as-of rows, no price; a bank or insurer reads None
    pub ocf_at_chg: Option<f64>,
    pub capex_abn: Option<f64>,
    // (#1353) the paper route's capx_gr3 twin. `capx_gr3`: capex (OCF minus FCF, each the filing's margin times
    // its revenue) over the capex 3 fiscal years back, minus 1, %, off the as-of rows and kept for every firm, as
    // JKP keeps banks. `capx_pct`: its same-date percentile, 0-100, HIGH = LOW capex growth (the paper's buy
    // side). Backtest stamps `capx_pct`; (#1355) live too, `stamp_capx_pct`
    pub capx_gr3: Option<f64>,
    pub capx_pct: Option<f64>,
    // (#1404) the paper route's fcf_me twin. `fcf_yield`: the as-of fiscal year's FCF (`fcf_ttm`) over the as-of
    // market cap, %, SIGN KEPT, so a cash burner ranks last as JKP keeps it; no financial filter. `fcf_pct`: its
    // same-date percentile, 0-100, high = FCF-rich. The backtest fills both; (#1406) live too, `stamp_fcf_pct`
    pub fcf_yield: Option<f64>,
    pub fcf_pct: Option<f64>,
    // (#1413) the paper route's noa_gr1a twin. `noa_gr1a`: net operating assets (net debt plus book, the level
    // `noa` reads) now minus a fiscal year back, over that year's total assets, %, off the as-of rows; no financial
    // filter, as JKP keeps every firm. `noa_pct`: its same-date percentile, 0-100, HIGH = SLOW NOA growth (the
    // paper's buy side). `fund_factors` fills `noa_gr1a` live and in the backtest; only the backtest stamps `noa_pct`
    pub noa_gr1a: Option<f64>,
    pub noa_pct: Option<f64>,
    // (#1415) the paper route's nfna_gr1a twin. `nfna_gr1a`: net financial assets (short-term investments minus
    // total debt) now minus a fiscal year back, over NOW's total assets, %, off the as-of rows; no financial filter,
    // as JKP keeps every firm. `nfna_pct`: its same-date percentile, 0-100, HIGH = FAST NFNA growth, the paper's buy
    // side (a firm paying debt down). `fund_factors` fills `nfna_gr1a` live and in the backtest; only the backtest
    // stamps `nfna_pct`
    pub nfna_gr1a: Option<f64>,
    pub nfna_pct: Option<f64>,
    // (#1417) the paper route's dbnetis_at twin. `dbnetis_at`: total debt now minus a fiscal year back, over NOW's
    // total assets, %, off the as-of rows; no financial filter, as JKP keeps every firm. `dbnet_pct`: its same-date
    // percentile, 0-100, HIGH = SLOW debt growth, the paper's buy side. `fund_factors` fills `dbnetis_at` live and in
    // the backtest; only the backtest stamps `dbnet_pct`
    pub dbnetis_at: Option<f64>,
    pub dbnet_pct: Option<f64>,
    // (#1419) the paper route's ocf_at_chg1 twin: `ocf_at_chg`'s (#1290) same-date percentile, 0-100, HIGH = the
    // cash return on assets ROSE most, the paper's buy side. Only the backtest stamps it
    pub ocf_pct: Option<f64>,
    // (#1301) directors' and officers' combined holding, % of the as-of share count. von Lilienfeld-Toal
    // and Ruenzi 2014 measure the CEO's stake; this is the wider directors-and-officers cut SEC's insider
    // data sets carry. Only the backtest fills it, under `insider`, from tests/insider_own.csv. PROBE-ONLY
    pub insider_own_pct: Option<f64>,
    pub exp_neg: Option<f64>,       // (#416) `ey_cagr`, high = the multiple CONTRACTED. PROBE-ONLY, None live
    // (#417) Ball et al. 2015 R&D-adjusted operating profitability, and Yartseva 2025 / Bessembinder's
    // "profit outgrew the balance sheet". Levels off the as-of rows, no price, weighted nowhere.
    pub op_rd: Option<f64>,          // (#417) (gross profit − SG&A) ÷ assets, %; XBRL SG&A already excludes R&D
    pub discipline: Option<f64>,     // (#417) 1y EBITDA growth − 1y asset growth, pts; high = profit outgrew assets
    // (#462) today's market cap in the REPORTING currency: `shares_ttm` × the close `price_in` converted
    // to it, so a cap divides cleanly by the filed levels above. Live only (the backtest leaves None),
    // read by the FCF-YLD, P/S and EV/EBITDA cells and nothing scored.
    pub cap_fund: Option<f64>,
    // (#522) the FAIR family's base, DISPLAY ONLY (never scored; `fcf_ttm` stays the backtest's level):
    // the MEDIAN fcf margin of the last 3 filed years × today's revenue ÷ 100, so one odd year (LEN 2025
    // 0.08% vs 6.3%) can't move FAIR. Measured on 957 SEC caches against the next 3 years' FCF: ties the
    // 1-year base on median error, fewest sign errors; 5y+ windows were worse. `oe_base` = the same on
    // owner earnings, fcf − stock-based comp (a missing SBC line reads 0).
    pub fcf_base: Option<f64>,
    pub oe_base: Option<f64>,
    // (#715) DISPLAY ONLY, FAIR's base on another line where FCF is the year's build-out, not what the owner
    // keeps (ARE, CEG read burn): a REIT's FFO (`FundRow::ffo_margin`) and a utility's net income.
    // `picks::fair_leg` picks one by sector; the (#523) shadow yields stay on FCF.
    // an empty leg is left out, so a FundFactors with no data still reads all-null (the fixture's FERG leak check)
    #[serde(default, skip_serializing_if = "FairLeg::is_empty")]
    pub ffo: FairLeg,
    #[serde(default, skip_serializing_if = "FairLeg::is_empty")]
    pub ni: FairLeg,
    pub sti: Option<f64>, // (#717) the as-of row's short-term investments: the burn runway's cash adds them. Display only
    // (V) this FILER never states an EPS anywhere in its series — not "not yet", not "loss-making",
    // not "no coverage at this cutoff". Read from the WHOLE `rows` slice, deliberately NOT through
    // `fund_as_of`: both callers that matter hand `fund_factors` the same full series (the backtest
    // loop and the live enrich), so a filer-level fact is identical on both sides at every cutoff. An
    // as-of version would gate a name historically and pass it live — the exact train-serve skew the
    // one-source rule exists to prevent. After the XBRL-instance fallback this is ARES alone: it tags
    // no per-share and no weighted-average element in the filing itself, so no source has it.
    pub eps_never_reported: bool,
    // (#542) DISPLAY ONLY, the as-of annual row's filing date, fiscal year end and reporting currency:
    // the REPORTS hover names the report its figures come from. Never scored.
    pub filed: Option<NaiveDate>,
    pub period_end: Option<NaiveDate>,
    pub currency: Option<String>,
    // (#545) the as-of row's TTM cash lines, kept only when their 10-Q was filed by the cutoff: they ride
    // the NEWEST row alone, so a backtest window never reads them. Display and the capex penalty only
    pub cash_ttm: Option<CashTtm>,
    // (#729) DISPLAY + track only, never scored: the census's six red flags in [`FAIL_FLAGS`] order, off
    // the newest row. None when nothing is filed, or the newest row was filed over 550 days before the cutoff
    pub red_flags: Option<[bool; 6]>,
}

/// (#715) One FAIR leg: the 3-year median margin × today's revenue, as `fcf_base`, and that line's own `yrs`
/// rate or its (#505) short span, as `fcf_cagr` / `fcf_cagr_short`.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FairLeg {
    pub base: Option<f64>,
    pub cagr: Option<f64>,
    pub short: Option<(f64, f64)>,
}

impl FairLeg {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// (Item 4) One open-market insider transaction parsed from an SEC Form 4: the transaction date and its
/// direction. (#789) The date is the TRADE date, not the filing date, so a trade made before a cutoff
/// counts even when its Form 4 was filed after it. The leak is the filing lag: 2 business days when
/// filed on time, longer for a late filer. Only `P` (purchase) and `S` (sale) are kept — option grants,
/// gifts, tax-withholding (codes A/G/F/M…) are noise for a "conviction buying" signal.
#[derive(Clone, Copy, Debug)]
pub struct InsiderTx {
    pub date: NaiveDate,
    pub buy: bool, // true = open-market purchase (P), false = open-market sale (S)
}

/// (Item 4) Net open-market insider conviction in the `window_days` BEFORE `cutoff`: (#buys − #sales),
/// counting each `InsiderTx` ±1. The window is keyed on the trade date, so a Form 4 filed on or after
/// the cutoff for a trade before it does leak in, by the filing lag (#789, see [`InsiderTx`]). Shadow
/// only: no shipped factor reads it. None when no transaction falls in the window (no coverage -> the factor stays
/// neutral, never a fabricated 0). Pure -> unit-tested without touching SEC.
pub fn insider_net_buys(txns: &[InsiderTx], cutoff: NaiveDate, window_days: i64) -> Option<f64> {
    let start = cutoff - Duration::days(window_days);
    let net: i64 = txns
        .iter()
        .filter(|t| t.date >= start && t.date < cutoff)
        .map(|t| if t.buy { 1 } else { -1 })
        .sum();
    let any = txns.iter().any(|t| t.date >= start && t.date < cutoff);
    any.then_some(net as f64)
}

/// (#1301) Insiders' combined holding as a % of `shares`, from the newest month dated BEFORE `cutoff`.
/// `rows` are (month end, shares held) sorted by date, as the backtest's table carries them; each row's
/// count is on the basis of the day it was filed, so it is multiplied by every split after that day to
/// meet `shares` on the chart's basis (the [`restate_for_splits`] discipline). None with no row, no
/// positive share count, no stake, or a share above 100% (a units mix-up, never a real stake).
/// shortcut: rows are dated on the month end, so a split between the filing day and the month end is
/// missed and that one month reads off by the split ratio.
pub fn insider_own_pct(rows: &[(NaiveDate, f64)], splits: &[(NaiveDate, f64)], cutoff: NaiveDate, shares: Option<f64>) -> Option<f64> {
    let &(d, held) = rows.iter().take_while(|(d, _)| *d < cutoff).last()?;
    let pct = 100.0 * held * split_factor_since(splits, d) / shares?;
    (pct > 0.0 && pct <= 100.0).then_some(pct) // a zero or negative count reads 0, inf or NaN: all out
}

/// (#448) (buys, sales) over the same [cutoff−window, cutoff) as `insider_net_buys`, for the page's
/// INS-B/S cell. Display only: the net count above is the scored factor, and it stays off.
pub fn insider_counts(txns: &[InsiderTx], cutoff: NaiveDate, window_days: i64) -> (u32, u32) {
    let start = cutoff - Duration::days(window_days);
    txns.iter()
        .filter(|t| t.date >= start && t.date < cutoff)
        .fold((0, 0), |(b, s), t| if t.buy { (b + 1, s) } else { (b, s + 1) })
}

/// (#518) One 13F manager's change in one name, public on `filed`: `add` = more shares than the quarter
/// before (a new position included, a split not), else fewer or none. Berkshire's Form 4s land here too,
/// as manager [`HOLDER_BRK`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HolderTx {
    pub filed: NaiveDate,
    pub manager: u32,
    pub add: bool,
}

/// (#518) The manager id Berkshire's 13Fs and Form 4s carry.
pub const HOLDER_BRK: u32 = 0;
/// (#614) The id of Berkshire's HOLDINGS, not a manager: one record per CUSIP each 13F quarter holds
/// (`add`) and per CUSIP gone the quarter after, so [`holder_flags`] replays the live `W` flag.
pub const HOLDER_BRK_HELD: u32 = u32::MAX;
/// (#518) How long a filed change counts: 13Fs land up to 45 days after the quarter, so 135 days keeps
/// one quarter's filing plus the next quarter's, and a manager's newer change replaces its older one.
pub const HOLDER_WINDOW_DAYS: i64 = 135;

/// (#518) What the 13F record said about one name just before `cutoff`.
#[derive(Debug, Default, PartialEq)]
pub struct HolderFlags {
    /// Berkshire's newest change in the window is an add.
    pub brk_add: bool,
    /// (#614) The newest [`HOLDER_BRK_HELD`] record in the window holds it.
    pub brk_held: bool,
    /// Managers whose newest change in the window is an add.
    pub adders: u32,
    /// Those adders minus the managers whose newest change is a trim or exit.
    pub net: i32,
}

/// (#518) Each manager's NEWEST change filed in [cutoff - [`HOLDER_WINDOW_DAYS`], cutoff), counted. The
/// filing date is the look-ahead guard (unlike [`insider_net_buys`], which keys on the trade date): a
/// 13F's report date is 45 days older than anyone could read it. On a same-day tie the first change listed stands. A [`HOLDER_BRK_HELD`]
/// record sets `brk_held` and is never an adder.
pub fn holder_flags(txs: &[HolderTx], cutoff: NaiveDate) -> HolderFlags {
    let start = cutoff - Duration::days(HOLDER_WINDOW_DAYS);
    let mut newest: BTreeMap<u32, HolderTx> = BTreeMap::new();
    for t in txs.iter().filter(|t| t.filed >= start && t.filed < cutoff) {
        let e = newest.entry(t.manager).or_insert(*t);
        if t.filed > e.filed {
            *e = *t;
        }
    }
    let mut f = HolderFlags::default();
    for t in newest.values() {
        if t.manager == HOLDER_BRK_HELD {
            f.brk_held = t.add;
        } else if t.add {
            f.adders += 1;
            f.net += 1;
            f.brk_add |= t.manager == HOLDER_BRK;
        } else {
            f.net -= 1;
        }
    }
    f
}

/// (#559) A company name reduced to the words both the FEC and the SEC spell alike: upper case, `&` read
/// as AND, parentheticals and SEC state tags (`/DE/`) dropped, `.` and `'` closed up, other punctuation a
/// space, cut at the first PAC word (a committee name or a connected-org field that carries one), and the
/// legal-form words removed. The crosswalk matches on EQUAL keys only.
pub fn pac_name_key(name: &str) -> String {
    const PAC: [&str; 4] = ["PAC", "POLITICAL", "EMPLOYEE", "EMPLOYEES"];
    const FORM: [&str; 21] = [
        "INC", "INCORPORATED", "CORP", "CORPORATION", "CO", "COMPANY", "COMPANIES", "LTD", "LIMITED", "PLC",
        "LLC", "LP", "NV", "SA", "AG", "THE", "DE", "HOLDINGS", "HOLDING", "GROUP", "AND",
    ];
    let up = name.to_uppercase().replace('&', " AND ");
    let mut bare = String::new();
    let mut depth = 0u32;
    for c in up.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => bare.push(c),
            _ => {}
        }
    }
    let unslashed: Vec<&str> = bare.split('/').step_by(2).collect();
    let words: String = unslashed
        .join(" ")
        .chars()
        .filter(|c| !matches!(c, '.' | '\''))
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect();
    words
        .split_whitespace()
        .take_while(|w| !PAC.contains(w))
        .filter(|w| !FORM.contains(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// (#559) One cycle's Cooper-Gulen-Ovtchinnikov breadth per corporation: the candidates its PACs gave a
/// net positive sum (`24K` gifts, memo rows skipped, refunds netted), summed over every PAC whose key is
/// the same. `cm` = the committee master, `pas2` = committee-to-candidate gifts, both pipe-delimited.
/// Keyed by [`pac_name_key`] -> (the first raw name seen, the count); every ORG_TP `C` org is listed,
/// a PAC that gave nothing at 0.
pub fn pac_cycle_breadth(cm: &str, pas2: &str) -> HashMap<String, (String, u32)> {
    let mut org_of: HashMap<&str, String> = HashMap::new();
    let mut out: HashMap<String, (String, u32)> = HashMap::new();
    for f in cm.lines().map(|l| l.split('|').collect::<Vec<_>>()) {
        if f.len() < 14 || f[12] != "C" {
            continue;
        }
        let raw = if f[13].trim().is_empty() { f[1] } else { f[13] }.trim();
        let key = pac_name_key(raw);
        if key.is_empty() {
            continue;
        }
        out.entry(key.clone()).or_insert_with(|| (raw.to_string(), 0));
        org_of.insert(f[0], key);
    }
    let mut net: HashMap<(&str, &str), f64> = HashMap::new();
    for f in pas2.lines().map(|l| l.split('|').collect::<Vec<_>>()) {
        if f.len() < 20 || f[5] != "24K" || f[19] == "X" || f[16].is_empty() {
            continue;
        }
        let (Some(key), Ok(amt)) = (org_of.get(f[0]), f[14].trim().parse::<f64>()) else { continue };
        *net.entry((key.as_str(), f[16])).or_default() += amt;
    }
    for ((key, _), _) in net.into_iter().filter(|(_, amt)| *amt > 0.0) {
        if let Some(e) = out.get_mut(key) {
            e.1 += 1;
        }
    }
    out
}

/// (#559) The FEC posts a cycle's last quarter weeks after the year ends; 90 days stands in for that lag.
pub const PAC_LAG_DAYS: i64 = 90;

/// (#559) The newest two-year cycle (named by its even year) that had ended [`PAC_LAG_DAYS`] before
/// `cutoff`: 2005-03-31 reads the 2004 cycle, a day earlier the 2002 one.
pub fn pac_cycle(cutoff: NaiveDate) -> i32 {
    let ready = cutoff - Duration::days(PAC_LAG_DAYS);
    let y = if (ready.month(), ready.day()) == (12, 31) { ready.year() } else { ready.year() - 1 };
    y - y.rem_euclid(2)
}

/// (Item 3) A per-name blend of the available as-of factors for the `"composite"` `growth_fund_factor`.
/// shortcut: a plain mean of the factors present — they're all growth-%/points of similar magnitude, so
/// averaging is a defensible first cut. CEILING: a true cross-sectional rank-normalisation (0..1 across
/// the cutoff's universe) would be scale-clean, but `select_fund_factor` sees ONE name with no peer
/// context; lift it to a universe rank in the backtest layer IF the sweep shows the composite earns its
/// place. None until ≥2 factors are present (a 1-factor "composite" IS that factor — route it directly).
fn composite_factor(f: &FundFactors) -> Option<f64> {
    let vals: Vec<f64> =
        [f.rev_cagr, f.rev_accel, f.gross_margin, f.op_margin, f.margin_trend, f.eps_growth].into_iter().flatten().collect();
    (vals.len() >= 2).then(|| vals.iter().sum::<f64>() / vals.len() as f64)
}

/// (#412) The Beneish (1999) 8-variable M-score of `now` against the prior fiscal year `prev`; higher =
/// more likely an earnings manipulator. SGI and TATA are required. Any other index leg with a missing
/// input, a zero base or a non-finite ratio reads 1.0 (no change year over year). shortcut: neutral fill
/// is a practitioner convention I couldn't source to BLN; strict all-8 is the upgrade if this ever
/// ships. `prev` must be an EARLIER fiscal year: a stale as-of pair is one row twice and would read no
/// change on every leg.
pub fn beneish_m(now: &FundRow, prev: &FundRow) -> Option<f64> {
    if prev.period_end >= now.period_end {
        return None;
    }
    let idx = |a: Option<f64>, b: Option<f64>| {
        a.zip(b).filter(|&(_, b)| b != 0.0).map(|(a, b)| a / b).filter(|v| v.is_finite()).unwrap_or(1.0)
    };
    let sgi = now.revenue? / prev.revenue.filter(|&r| r > 0.0)?;
    let tata = (now.net_margin? - now.ocf_margin?) * now.revenue? / 100.0 / now.assets.filter(|&a| a > 0.0)?;
    Some(
        -4.84 + 0.92 * idx(now.rec_margin, prev.rec_margin)
            + 0.528 * idx(prev.gross_margin, now.gross_margin)
            + 0.404 * idx(now.soft_assets, prev.soft_assets)
            + 0.892 * sgi
            + 0.115 * idx(prev.dep_rate, now.dep_rate)
            - 0.172 * idx(now.sga_margin, prev.sga_margin)
            + 4.679 * tata
            - 0.327 * idx(now.lev, prev.lev),
    )
}

/// (#413) Perpetual-inventory capital stock, the OpenAP `OrgCap` recursion: K = oldest flow ÷ (g + δ)
/// with g = 0.1, then K = (1 − δ)·K + flow for each newer year. The run walks back from the as-of row
/// and stops at the first year with no flow or not ~1y from the next (the `rev_stability` window), so a
/// tag gap re-seeds instead of carrying a stale stock across a missing year. Only rows filed by `cutoff`
/// count. None when the as-of row itself has no flow.
/// shortcut: nominal flows (no CPI deflator) and no industry-neutral sort, since the AUC table reads within
/// the held book. Deflate before this ever ships as a weight.
pub fn capital_stock(rows: &[FundRow], cutoff: NaiveDate, delta: f64, flow: impl Fn(&FundRow) -> Option<f64>) -> Option<f64> {
    let now = fund_as_of(rows, cutoff)?;
    let mut hist: Vec<&FundRow> = rows.iter().filter(|r| r.filed <= cutoff && r.period_end <= now.period_end).collect();
    hist.sort_by_key(|r| r.period_end);
    let (mut run, mut prev) = (Vec::new(), None::<NaiveDate>); // run is newest first
    for r in hist.iter().rev() {
        let yearly = prev.is_none_or(|p| (300..=430).contains(&(p - r.period_end).num_days()));
        match flow(r).filter(|_| yearly) {
            Some(f) => run.push(f),
            None => break,
        }
        prev = Some(r.period_end);
    }
    let (&oldest, newer) = run.split_last()?;
    Some(newer.iter().rev().fold(oldest / (0.1 + delta), |k, f| (1.0 - delta) * k + f))
}

/// (#728) Flag letters, in [`red_flags`]' order.
pub const FAIL_FLAGS: [char; 6] = ['L', '2', 'B', 'I', 'R', 'D'];

/// (#728) The six red flags, fixed before the census ran: a loss, a second loss year running, an
/// operating cash burn, interest cover under 1.5x, revenue down over 10% on the year, and a share count
/// up over 10%. `prev` is the fiscal year before `now`.
/// (#1064) D carries a 1e-9 slack: an exact 10% issuance reads -10.000000000000009 through `yoy_pct`
/// (110/100 rounds up), while R's exact 10% fall reads -9.999999999999998 and stays clean.
fn red_flags(now: &FundRow, prev: Option<&FundRow>, rev_yoy: Option<f64>, buyback_yield: Option<f64>) -> [bool; 6] {
    let loss = |r: &FundRow| r.net_margin.is_some_and(|m| m < 0.0);
    [
        loss(now),
        loss(now) && prev.is_some_and(loss),
        now.ocf_margin.is_some_and(|m| m < 0.0),
        now.interest_cover.is_some_and(|c| c < 1.5),
        rev_yoy.is_some_and(|g| g < -10.0),
        buyback_yield.is_some_and(|b| b < -10.0 - 1e-9),
    ]
}

/// (#784) The rows as they could be read at `cutoff` under `sec_line_filed_gate`: a row with a line filed
/// after the cutoff is served as its strict twin. shortcut: clones every row per call; borrow the untouched
/// ones if the walk slows.
fn rows_at(rows: &[FundRow], cutoff: NaiveDate) -> Vec<FundRow> {
    rows.iter().map(|r| r.strict.as_deref().filter(|_| r.full_from > Some(cutoff)).unwrap_or(r).clone()).collect()
}

/// Derive the as-of fundamental factors at `cutoff` from filed statements, looking back ~`yrs`. The
/// as-of row `now` (`fund_as_of`) and every older row (`back(k)`, found by fiscal period, #676) are read
/// only when filed by `cutoff`, so NOTHING after the cutoff's filing leaks in (look-ahead guard). A
/// growth needs a positive base to be meaningful, so a non-positive denominator -> None, never a
/// garbage ratio. note: EPS CAGR only when both endpoints are positive (a sign flip isn't a CAGR).
pub fn fund_factors(rows: &[FundRow], cutoff: NaiveDate, yrs: i64) -> FundFactors {
    let held;
    let rows = if crate::config::sec_line_filed_gate() {
        held = rows_at(rows, cutoff);
        &held[..]
    } else {
        rows
    };
    let now = fund_as_of(rows, cutoff);
    // (#676) `back(k)`: the statement k fiscal years before `now`, found by PERIOD END. Stepping back by FILING
    // date (`fund_as_of(cutoff - k*365)`) lands a year off whenever filing dates drift: a late 10-K made `yr_ago`
    // the same row as `now` (rev_1y read 0), and a drifting calendar made a 6-year span 5 or 7. The window is
    // 45 days either side of the target; real period ends sit within 10 of it and nothing sits in 10-60. A row
    // still has to be filed by `cutoff`; the latest filed wins, newest `period_end` on a tie (as `fund_as_of`).
    let back = |k: i64| {
        let target = now?.period_end - Duration::days(k * 365);
        rows.iter()
            .filter(|r| r.filed <= cutoff && (r.period_end - target).num_days().abs() <= 45)
            .max_by_key(|r| (r.filed, r.period_end))
    };
    let long_ago = back(yrs);
    let yr_ago = back(1);
    let grow = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (Some(a), Some(b)) if b > 0.0 => Some((a / b - 1.0) * 100.0),
        _ => None,
    };
    let rev_cagr = grow(now.and_then(|r| r.revenue), long_ago.and_then(|r| r.revenue)).map(|c| cagr(c, yrs as f64));
    // (#522) `fcf_base`/`oe_base`: the three rows a fiscal year apart, median margin. (#676) The windows
    // are 91 days wide and 365 apart, so no row can fill two of them and the old `dedup_by_key` is gone.
    let margin_base = |m: fn(&FundRow) -> Option<f64>| {
        let years: Vec<&FundRow> = [0, 1, 2].iter().filter_map(|k| back(*k)).collect();
        Some(median(years.iter().filter_map(|r| m(r)).collect())? * now?.revenue? / 100.0)
    };
    let rev_1y = grow(now.and_then(|r| r.revenue), yr_ago.and_then(|r| r.revenue));
    // (#484) the same rate on FCF (`fcf_ttm`'s level, unscaled: a ratio of two levels needs no ÷100); a burn
    // or a zero at either end is no growth rate at all
    let fcf = |r: Option<&FundRow>| r.and_then(|r| Some(r.fcf_margin? * r.revenue?)).filter(|f| *f > 0.0);
    // (#498) ...and when the yrs-back row filed NO FCF figure (a company-private capex tag the free API
    // omits: NVDA's FY2013-21), the OLDEST newer row >= 3y before `now` that has one stands in, over its
    // own span. A burn is a figure, so it still reads None; no such row -> None, as before.
    // (#1065) Both spans below (1085 and 720 days) take 10 days short of whole years, as (#676)'s windows
    // do: three 52-week fiscal years end 1092 days apart and two end 728, so SNDK read n/a in REV-5Y,
    // FCF-5Y and FAIR for a year.
    let fcf_from = match (now, long_ago) {
        (Some(n), Some(old)) if old.fcf_margin.is_none() => rows
            .iter()
            .filter(|r| r.filed <= cutoff && r.fcf_margin.is_some() && r.period_end > old.period_end)
            .filter(|r| (n.period_end - r.period_end).num_days() >= 1085)
            .min_by_key(|r| r.period_end)
            .map(|r| (r, (n.period_end - r.period_end).num_days() as f64 / 365.25)),
        _ => long_ago.map(|r| (r, yrs as f64)),
    };
    let fcf_cagr = fcf_from.and_then(|(r, span)| grow(fcf(now), fcf(Some(r))).map(|c| cagr(c, span)));
    // (#505) no row `yrs` back at all (HOOD, RDDT, SNDK): the oldest row 2+ years before `now`, over its span
    let first_2y = now.filter(|_| long_ago.is_none()).and_then(|n| {
        rows.iter()
            .filter(|r| r.filed <= cutoff && (n.period_end - r.period_end).num_days() >= 720)
            .min_by_key(|r| r.period_end)
            .map(|r| (r, (n.period_end - r.period_end).num_days() as f64 / 365.25))
    });
    let rev_cagr_short = first_2y.and_then(|(r, span)| grow(now.and_then(|n| n.revenue), r.revenue).map(|c| (cagr(c, span), span)));
    let fcf_cagr_short = first_2y.and_then(|(r, span)| grow(fcf(now), fcf(Some(r))).map(|c| (cagr(c, span), span)));
    // (#715) the same base and rates on another margin line. No (#498) stand-in: that bridges a capex tag gap.
    let leg = |m: fn(&FundRow) -> Option<f64>| {
        let level = |r: Option<&FundRow>| r.and_then(|r| Some(m(r)? * r.revenue?)).filter(|v| *v > 0.0);
        FairLeg {
            base: margin_base(m),
            cagr: grow(level(now), level(long_ago)).map(|c| cagr(c, yrs as f64)),
            short: first_2y.and_then(|(r, span)| grow(level(now), level(Some(r))).map(|c| (cagr(c, span), span))),
        }
    };
    // (#702) the rows those rates divide by: the `yrs`-back row (FCF's own stand-in), else the oldest 2+ years back.
    // No row filed by `cutoff` at all is a gap, not "—": every factor is None and the flags stay false with them.
    let base = long_ago.or(first_2y.map(|(r, _)| r));
    let rev_dash = now.is_some() && base.is_none_or(|r| r.revenue.is_some_and(|v| v <= 0.0));
    let fcf_dash = now.is_some() && fcf_from.or(first_2y).map_or(base.is_none(), |(r, _)| r.fcf_margin.zip(r.revenue).is_some_and(|(m, v)| m * v <= 0.0));
    // (P3) same two endpoints, same `grow` positivity guard and the same `cagr` annualiser as rev_cagr
    // above — one definition of a growth rate, per the house rule — then NEGATED so a slow-growing
    // asset base ranks high alongside the other safety factors.
    let asset_growth =
        grow(now.and_then(|r| r.assets), long_ago.and_then(|r| r.assets)).map(|c| -cagr(c, yrs as f64));
    let rev_accel = match (rev_1y, rev_cagr) {
        (Some(a), Some(c)) => Some(a - c),
        _ => None,
    };
    let margin_trend = match (now.and_then(|r| r.op_margin), yr_ago.and_then(|r| r.op_margin)) {
        (Some(a), Some(b)) => Some(a - b),
        _ => None,
    };
    // (#1290) the two legs `ocf_at_chg` and `capex_abn` read: cash return on assets, %, and capex over revenue, %
    let ocf_at = |r: Option<&FundRow>| {
        r.filter(|r| !r.financial).and_then(|r| Some(r.ocf_margin? * r.revenue? / r.assets.filter(|a| *a > 0.0)?))
    };
    let capex_rev = |k: i64| back(k).and_then(|r| Some(r.ocf_margin? - r.fcf_margin?));
    // `yrs`-year EPS CAGR, CHAINED rather than taken end-to-end. The two endpoints come from two
    // filings written on two different share bases, so dividing them straddles every split in between:
    // TPL reads -21.0%/yr that way against +22.6%/yr real. Compounding each year's own same-filing
    // ratio never crosses a basis at all — each step is two numbers off one income statement.
    // Look-ahead-free: a step is fully determined by its row's own filing, and rows are already
    // filtered to `filed <= cutoff`, so nothing here is knowable earlier than it was filed.
    let eps_growth = {
        let mut yearly: Vec<&FundRow> = rows
            .iter()
            .filter(|r| r.filed <= cutoff && r.period_end > cutoff - Duration::days((yrs + 1) * 365))
            .collect();
        yearly.sort_by_key(|r| r.period_end);
        let steps: Vec<f64> = yearly
            .iter()
            .rev()
            .take(yrs as usize)
            .filter_map(|r| match (r.eps, r.prior_eps) {
                // both legs positive or the ratio is not a growth rate: a swing through a loss makes
                // -0.5 -> +1.0 read as "-300% growth", which would poison the whole product.
                (Some(e), Some(p)) if e > 0.0 && p > 0.0 => Some(e / p),
                _ => None,
            })
            .collect();
        if steps.len() == yrs as usize {
            Some(cagr((steps.iter().product::<f64>() - 1.0) * 100.0, yrs as f64))
        } else {
            // Chain broken (a loss year, a missing comparative, thin history) -> the old endpoint read,
            // still behind the per-year share guard. Endpoint-and-guard is the fallback, never the
            // primary: it can only ever blank a splitter, never measure one.
            let split_in_window = {
                let mut sh: Vec<(NaiveDate, f64)> = yearly
                    .iter()
                    .filter(|r| r.period_end >= cutoff - Duration::days(yrs * 365))
                    .filter_map(|r| r.shares.map(|s| (r.period_end, s)))
                    .collect();
                sh.sort_by_key(|(e, _)| *e);
                sh.windows(2).any(|w| w[0].1 > 0.0 && ((w[1].1 / w[0].1 - 1.0) * 100.0).abs() > 40.0)
            };
            match (now.and_then(|r| r.eps), long_ago.and_then(|r| r.eps)) {
                (Some(a), Some(b)) if a > 0.0 && b > 0.0 && !split_in_window => {
                    Some(cagr((a / b - 1.0) * 100.0, yrs as f64))
                }
                _ => None,
            }
        }
    };
    // as-of buyback yield: 1y share-count change, sign-flipped (shares shrank -> positive = buying back).
    // Reads the as-of row's OWN same-filing comparative, so a split no longer reads as a 200% issuance
    // and a genuine issuance is no longer thrown away with it. Needs only the FundRows -> fully as-of
    // (no price), and look-ahead-free: both numbers were printed in the row's own filing.
    let buyback_yield = match now.and_then(|r| r.prior_shares) {
        Some(p) => yoy_pct(now.and_then(|r| r.shares), Some(p)).map(|d| -d),
        // no comparative in that filing -> the old cross-filing read, still guarded (see eps_yoy_split_safe)
        None => match (now.and_then(|r| r.shares), yr_ago.and_then(|r| r.shares)) {
            (Some(a), Some(b)) if b > 0.0 => {
                let d = (a / b - 1.0) * 100.0;
                (d.abs() <= 40.0).then_some(-d)
            }
            _ => None,
        },
    };
    // (round 109) margin stability: negated sample stddev of net_margin over the last `yrs`+1 as-of
    // rows, oldest-first so the take() grabs the most RECENT filings. ≥3 values required (2 points =
    // a line, not a dispersion). CAVEAT: FMP rows are QUARTERLY — seasonality inflates the std; the
    // validated lane (fund_source sec) files one annual row per year, which is what the sweep grades.
    let margin_stability = {
        let mut ms: Vec<(NaiveDate, f64)> =
            rows.iter().filter(|r| r.filed <= cutoff).filter_map(|r| r.net_margin.map(|m| (r.period_end, m))).collect();
        ms.sort_by_key(|(e, _)| *e);
        let vals: Vec<f64> = ms.iter().rev().take(yrs as usize + 1).map(|(_, m)| *m).collect();
        neg_sample_std(&vals)
    };
    // (#407) revenue-growth stability: the same recipe on YoY revenue growth. The last `yrs`+1 as-of rows,
    // oldest-first; a pair counts only when its period ends sit 300-430 days apart. The growth is the RATIO
    // in points, not ratio − 1: a shift never moves a std, so the − 1 would be arithmetic nothing can see.
    let rev_stability = {
        let mut rs: Vec<(NaiveDate, f64)> = rows
            .iter()
            .filter(|r| r.filed <= cutoff)
            .filter_map(|r| r.revenue.filter(|v| *v > 0.0).map(|v| (r.period_end, v)))
            .collect();
        rs.sort_by_key(|(e, _)| *e);
        let recent = &rs[rs.len().saturating_sub(yrs as usize + 1)..];
        let growth: Vec<f64> = recent
            .windows(2)
            .filter(|w| (300..=430).contains(&(w[1].0 - w[0].0).num_days()))
            .map(|w| w[1].1 / w[0].1 * 100.0)
            .collect();
        neg_sample_std(&growth)
    };
    // (P2) accrual gap = −(eps − fcf_ps) / max(|eps|, floor). A filer earning 3.00 a share on 3.00 of
    // per-share free cash flow scores 0; one earning 3.00 on 0.50 of cash scores −0.83.
    //
    // fcf_ps is DERIVED here (fcf_margin · revenue ÷ shares): no feed we run files a per-share FCF line.
    // (#864) The premium `FundRow::fcf_ps` placeholder that never populated is gone.
    //
    // `shares` is the DILUTED WEIGHTED AVERAGE, not the period-end count, so the fcf_ps in here is not
    // a quotable per-share FCF and should never be printed as one. It is consistent across the series
    // and across filers, which is all a cross-sectional rank needs — and crucially `eps` is struck on
    // that same weighted average, so both legs of the subtraction sit on one share basis.
    let accrual_gap = now.and_then(|r| {
        // the floor stops a near-zero EPS from turning one cent of accrual into a ratio in the
        // hundreds. It is denominated in the filer's REPORTING currency, so it only bites where the
        // per-share unit is small — which is the intended shape: the guard is against eps ~= 0.
        const EPS_FLOOR: f64 = 0.5;
        let (rev, margin, eps, shares) = (r.revenue?, r.fcf_margin?, r.eps?, r.shares?);
        (shares > 0.0).then(|| -((eps - margin / 100.0 * rev / shares) / eps.abs().max(EPS_FLOOR)))
    });
    FundFactors {
        rev_cagr,
        rev_accel,
        fcf_cagr,
        rev_cagr_short,
        fcf_cagr_short,
        rev_dash,
        fcf_dash,
        gross_margin: now.and_then(|r| r.gross_margin),
        op_margin: now.and_then(|r| r.op_margin),
        margin_trend,
        eps_growth,
        // (REV-YoY) the fast leg `rev_accel` already subtracts — surfaced instead of discarded, so the
        // 1y rate can be priced apart from the accel it feeds. Fills wherever a year-ago row exists,
        // which is far more of the sample than `rev_cagr`'s `yrs`-year reach.
        rev_yoy: rev_1y,
        // (EPS-YoY) the row's OWN prior-year comparative, so the ratio never straddles a split — the
        // same join `income_snapshot` and the report table use. Falls back to the cross-filing read
        // (guarded) only for a filing that carried no comparative.
        eps_yoy: match now.and_then(|r| r.prior_eps) {
            Some(p) => yoy_pct(now.and_then(|r| r.eps), Some(p)),
            None => eps_yoy_split_safe(
                now.and_then(|r| r.eps),
                yr_ago.and_then(|r| r.eps),
                now.and_then(|r| r.shares),
                yr_ago.and_then(|r| r.shares),
            ),
        },
        // (NET%) as-of level through the same one-line join as op_margin above
        net_margin: now.and_then(|r| r.net_margin),
        roe: now.and_then(|r| r.roe), // as-of level through fund_as_of, same look-ahead guard as the margins
        // the SCORED quality level, resolved from the same as-of row. `roe` above stays raw so the
        // factor sweep can still price it standalone; everything that feeds the ranking reads this.
        quality: now.and_then(core_quality), // (#491) on core earnings
        // (#43) same as-of row, same look-ahead guard — every input is a LEVEL already on it, so this
        // costs no fetch. Any missing leg -> None (neutral), never a fabricated 0.
        roic: now.and_then(|r| roic_return(r.revenue, r.op_margin, r.net_margin, r.roe, r.roa, r.net_debt)),
        financial: now.is_some_and(|r| r.financial),
        insider_net_buys_90d: None, // (Item 4) SEC-sourced, set in the backtest loop, not from FMP rows
        eps_ttm: now.and_then(|r| r.eps), // (Item 19) as-of EPS level; earnings_yield needs price, set by caller
        core_factor: now.and_then(core_factor),
        earnings_yield: None,             // (Item 19) needs the as-of price -> filled in the backtest loop, not here
        // (EV/EBITDA) as-of levels through the same fund_as_of guard; ebitda_yield needs price -> caller fills
        ebitda_ttm: now.and_then(|r| r.ebitda),
        shares_ttm: now.and_then(|r| r.shares),
        net_debt: now.and_then(|r| r.net_debt),
        debt: now.and_then(|r| r.debt),
        ebitda_yield: None,
        // (PEG) needs the as-of price AND CAGR, which this fn has no access to -> filled by the CALLER.
        // THREE call sites must each remember, and a miss is SILENT (select_fund_factor just reads None
        // and the tilt vanishes with no error): the backtest loop (commands/backtest.rs), the live enrich
        // (fetch.rs::enrich_fund_factor), and report.rs's verdict mirror. The last two were each missing
        // it once. Adding a price-dependent factor here means auditing all three.
        peg_yield: None,
        buyback_yield,
        // (round 107) survival levels: same as-of join as the margins, no derivation needed
        fcf_margin: now.and_then(|r| r.fcf_margin),
        interest_cover: now.and_then(|r| r.interest_cover),
        net_cash_rev: now.and_then(|r| r.net_cash_rev),
        margin_stability,
        accrual_gap,
        asset_growth,
        gp_assets: now.and_then(|r| Some(r.gross_margin? * r.revenue? / r.assets.filter(|a| *a > 0.0)?)),
        cf_assets: now.and_then(|r| Some(r.fcf_margin? * r.revenue? / r.assets.filter(|a| *a > 0.0)?)),
        // (#411) roe 0 or assets 0 reads inf/NaN and drops out, as `book_ttm` below does
        noa: now.and_then(|r| Some(-(r.net_debt? + r.net_margin? * r.revenue? / r.roe?) * 100.0 / r.assets?)).filter(|v| v.is_finite()),
        op_leverage: now.and_then(|r| Some(r.revenue? * (100.0 - r.op_margin?) / r.assets.filter(|a| *a > 0.0)?)),
        mscore: now.zip(yr_ago).and_then(|(n, p)| beneish_m(n, p)).map(|m| -m),
        sbc: now.and_then(|r| r.sbc_margin).map(|s| -s),
        goodwill: now.and_then(|r| r.gw_assets).map(|g| -g),
        // (#413) a missing goodwill tag reads 0, and so does missing R&D in the EKP flow: XBRL SG&A
        // excludes R&D, while Compustat's XSGA, the paper's flow, includes it
        org_cap: capital_stock(rows, cutoff, 0.15, |r| Some(r.sga_margin? * r.revenue? / 100.0))
            .zip(now.and_then(|r| r.assets.filter(|a| *a > 0.0)))
            .map(|(k, a)| k / a * 100.0),
        int_book_ttm: now
            .and_then(|r| {
                let book = r.net_margin? * r.revenue? / r.roe?;
                let gw = r.gw_assets.zip(r.assets).map_or(0.0, |(g, a)| g * a / 100.0);
                let int = capital_stock(rows, cutoff, 0.20, |x| {
                    Some((x.sga_margin? + x.rnd_margin.unwrap_or(0.0)) * x.revenue? / 100.0)
                })?;
                Some(book - gw + int)
            })
            .filter(|b| b.is_finite()),
        int_yield: None,
        rev_stability,
        // (#408) levels only; the yields and the composite are the backtest's to fill (price, cohort)
        fcf_ttm: now.and_then(|r| Some(r.fcf_margin? * r.revenue? / 100.0)),
        revenue_ttm: now.and_then(|r| r.revenue),
        fcf_ev_yield: None,
        sales_ev_yield: None,
        value_composite: None,
        // (#409) roe 0 (or a missing leg) is no book: the division reads inf/NaN and drops out
        book_ttm: now.and_then(|r| Some(r.net_margin? * r.revenue? / r.roe?)).filter(|b| b.is_finite()),
        book_yield: None,
        mcap: None,
        small_pct: None,
        ey_pct: None,
        mom61_pct: None,
        rnd_pct: None,
        // (#410) levels only, like (#408)
        rnd_ttm: now.and_then(|r| Some(r.rnd_margin? * r.revenue? / 100.0)),
        payout_ttm: now.and_then(|r| Some(r.payout_margin? * r.revenue? / 100.0)),
        rnd_yield: None,
        payout_yield: None,
        // (#532) shortcut: company totals, not RA's per share, since two filings' share counts straddle splits
        // (#424); and 3y, not `yrs`, because a 5y reach predates XBRL at 12y (rev_cagr reads n/a there). RA's
        // Fig B1 finds 3y and 5y alike. Missing R&D at either end is None: the AUC grades R&D filers only.
        rnd_growth: back(3).and_then(|old| {
            let rnd = |r: &FundRow| Some(r.rnd_margin? * r.revenue? / 100.0);
            let base = old.revenue.filter(|v| *v > 0.0)?;
            Some((rnd(now?)? - rnd(old)?) / base * 100.0)
        }),
        lynch_yield: None, // (#416) all three need a price
        sgr_yield: None,
        fair_yield: None, // (#523) need a price too
        oe_fair_yield: None,
        fcf_cap_yield: None,
        low_turnover: None, // (#531) needs the volume series
        // (#533) a bank's or insurer's receivables are loans, not trade credit, so its row reads None
        low_dro: now.filter(|r| !r.financial).and_then(|r| r.rec_margin).map(|m| -m * 3.65),
        // (#549) the (#545) column's rule: a financial row and a cash-burning one (OCF <= 0) read None
        capex_light: now
            .filter(|r| !r.financial)
            .and_then(|r| Some((r.ocf_margin.filter(|o| *o > 0.0)?, r.fcf_margin?)))
            .map(|(o, f)| -(o - f) / o * 100.0),
        // (#1278) the share counts sit on one split basis (`restate_for_splits`), so the ratio is issuance.
        // A ratio outside 0.6^5..1.4^5 (a zero count, a unit slip, a merger) reads None, not a CAGR
        share_iss_5y: now
            .zip(back(5))
            .and_then(|(n, o)| Some(n.shares? / o.shares?))
            .filter(|x| (0.6f64.powi(5)..=1.4f64.powi(5)).contains(x))
            .map(|x| -cagr((x - 1.0) * 100.0, 5.0)),
        netdebt_assets: now.and_then(|r| Some(-r.net_debt? / r.assets.filter(|a| *a > 0.0)? * 100.0)),
        // (#1278) each row's EPS against the prior year AS THE SAME FILING STATED IT; a missing year ends
        // the run. None below 3 fiscal years of rows, so a young filer can't read a short streak as 0
        eps_streak: back(2).map(|_| {
            (0..8).map_while(back).take_while(|r| r.eps.zip(r.prior_eps).is_some_and(|(e, p)| e > p)).count() as f64
        }),
        // (#1287) D&A = EBITDA − operating income, both off the same filing. 3 fiscal years, not the paper's
        // 5, for (#532)'s reason: a 5y reach predates XBRL at 12y. A bank's or insurer's row reads None, as
        // `low_dro`'s, and so does any year missing a leg. shortcut: a level against today's GICS sector, not
        // the paper's industry-year regression residual, and no write-down adjustment
        underdep: now.filter(|r| !r.financial).and_then(|_| {
            let (mut da, mut rev) = (0.0, 0.0);
            for k in 0..3 {
                let r = back(k)?;
                let s = r.revenue?;
                da += r.ebitda? - r.op_margin? * s / 100.0;
                rev += s;
            }
            (rev > 0.0).then(|| -da / rev * 100.0)
        }),
        cgo: None, // (#1287) needs the volume series
        // (#1290) Bouchaud-Krueger-Landier-Thesmar 2019, the JKP `ocf_at_chg1` row: OCF = the cash margin
        // times revenue, over the same filing's total assets, now against a fiscal year back
        ocf_at_chg: ocf_at(now).zip(ocf_at(yr_ago)).map(|(a, b)| a - b),
        // (#1290) Titman-Wei-Xie 2004: capex = OCF minus FCF, both % of the same filing's revenue. None
        // unless all 4 fiscal years carry both legs and the 3y mean is positive
        capex_abn: now.filter(|r| !r.financial).and_then(|_| {
            let mean = (1..4).map(capex_rev).sum::<Option<f64>>()? / 3.0;
            (mean > 0.0).then_some((capex_rev(0)? / mean - 1.0) * 100.0)
        }),
        // (#1353) Anderson-Garcia-Feijoo 2006, the JKP `capx_gr3` row: capex now over capex 3 fiscal years back,
        // minus 1, % (`grow`, so the old capex must be positive). No financial filter: JKP keeps every firm
        capx_gr3: {
            let capex = |k: i64| Some(capex_rev(k)? * back(k)?.revenue?);
            grow(capex(0), capex(3))
        },
        capx_pct: None,
        fcf_yield: None, // (#1404) needs the as-of price, set in the backtest loop and in enrich_fund_factor
        fcf_pct: None,
        // (#1413) Hirshleifer-Hou-Teoh-Zhang 2004, the JKP `noa_gr1a` row: NOA (net debt plus book, as `noa` builds
        // it) now minus a fiscal year back, over that year's assets, %. shortcut: JKP's NOA also counts minority
        // interest and preferred stock, which the rows do not carry. ROE 0 or assets 0 reads inf/NaN and drops out
        noa_gr1a: {
            let level = |r: &FundRow| Some(r.net_debt? + r.net_margin? * r.revenue? / r.roe?);
            yr_ago.and_then(|old| Some((level(now?)? - level(old)?) / old.assets? * 100.0)).filter(|v| v.is_finite())
        },
        noa_pct: None,
        // (#1415) Richardson-Sloan-Soliman-Tuna 2005, the JKP `nfna_gr1a` row: NFNA (short-term investments minus
        // total debt) now minus a fiscal year back, over now's assets, %, as JKP's chg_to_assets divides by current
        // at_x. A missing sti reads 0 (JKP coalesces ivst); a missing debt is None (JKP's debt_x is). shortcut: JKP
        // also adds long-term investments (ivao) and subtracts preferred stock, which the rows do not carry
        nfna_gr1a: {
            let level = |r: &FundRow| Some(r.sti.unwrap_or(0.0) - r.debt?);
            yr_ago.and_then(|old| Some((level(now?)? - level(old)?) / now?.assets? * 100.0)).filter(|v| v.is_finite())
        },
        nfna_pct: None,
        // (#1417) Bradshaw-Richardson-Sloan 2006, the JKP `dbnetis_at` row: net debt issuance over now's assets, %.
        // JKP falls back to dif12(dltt) and dif12(dlc) when the issuance and repayment flows are missing; we only
        // have that fallback. shortcut: a balance change also counts debt assumed in a deal, FX and lease
        // reclassifications, which the flows would not. A missing debt in either year is None (dif12 of a gap is)
        dbnetis_at: yr_ago
            .and_then(|old| Some((now?.debt? - old.debt?) / now?.assets? * 100.0))
            .filter(|v| v.is_finite()),
        dbnet_pct: None,
        ocf_pct: None, // (#1419) set by the backtest's stamp_cohort_ranks over `ocf_at_chg` above
        insider_own_pct: None, // (#1301) set in the backtest loop, from the insider holdings table
        exp_neg: None,
        op_rd: now.and_then(|r| Some((r.gross_margin? - r.sga_margin?) * r.revenue? / r.assets.filter(|a| *a > 0.0)?)),
        // (#417) 1y, not `yrs`: the end-to-end reach (asset_growth's) predates XBRL at 12y and reads n=0
        discipline: grow(now.and_then(|r| r.ebitda), yr_ago.and_then(|r| r.ebitda))
            .zip(grow(now.and_then(|r| r.assets), yr_ago.and_then(|r| r.assets)))
            .map(|(e, a)| e - a),
        cap_fund: None,
        fcf_base: margin_base(|r| r.fcf_margin),
        oe_base: margin_base(|r| Some(r.fcf_margin? - r.sbc_margin.unwrap_or(0.0))),
        ffo: leg(|r| r.ffo_margin),
        ni: leg(|r| r.net_margin),
        sti: now.and_then(|r| r.sti),
        // (V) `rows`, not `now` — see the field's doc. An EMPTY series is not "never reports", it is no
        // coverage at all (every ETF, every coin, every filer with no `fund`), so `!is_empty()` guards it.
        eps_never_reported: !rows.is_empty() && rows.iter().all(|r| r.eps.is_none()),
        filed: now.map(|r| r.filed),
        period_end: now.map(|r| r.period_end),
        currency: now.and_then(|r| r.currency.clone()),
        cash_ttm: now.and_then(|r| r.cash_ttm.clone()).filter(|c| c.filed <= cutoff),
        // (#728) `prev` is the latest fiscal year before `now`, not `yr_ago`: the census graded this read
        red_flags: now.filter(|n| (cutoff - n.filed).num_days() <= 550).map(|n| {
            let prev = rows.iter().filter(|r| r.filed <= cutoff && r.period_end < n.period_end).max_by_key(|r| (r.period_end, r.filed));
            red_flags(n, prev, rev_1y, buyback_yield)
        }),
    }
}

/// (FX) Convert only when BOTH currencies are known AND they differ. The empty half is the sharp edge:
/// Yahoo occasionally omits `meta.currency`, and `"" != "USD"` would send a plain US name through a
/// USD→EUR rate — an ~1.16x error on exactly the names this whole change promises not to touch. Unknown
/// therefore means "leave the price alone", never "assume it needs fixing".
///
/// One predicate so live, backtest and the P/E path can't drift into three subtly different rules.
pub fn needs_fx(from: &str, to: &str) -> bool {
    !from.is_empty() && !to.is_empty() && !from.eq_ignore_ascii_case(to)
}

/// (#82) How many of today's shares one share bought on `since` has become: the product of every
/// split ratio effective AFTER that date. 1.0 when there were none, which is the overwhelming case.
///
/// This exists because a journaled price and a freshly fetched chart disagree about what "one share"
/// means. Yahoo retro-adjusts `close` for splits, so a series read today prices the CURRENT share;
/// `.screen_snapshots.jsonl` holds the price as it was quoted on the day, for the share of that day.
/// Dividing the old price by this factor moves it into today's definition — and skipping that step
/// books a 10:1 split as a permanent -90%, in the one artefact whose whole purpose is to be an honest
/// out-of-sample record. `track` posted that number for real.
///
/// STRICTLY AFTER, not on-or-after: a split effective on the snapshot date is already in the price
/// that day's screen quoted, so counting it would correct a price that needs no correcting.
///
/// Returns a factor, never a corrected price, so the one direction this can be applied in is fixed at
/// the call site rather than argued about at each of them.
pub fn split_factor_since(splits: &[(NaiveDate, f64)], since: NaiveDate) -> f64 {
    splits.iter().filter(|(d, r)| *d > since && *r > 0.0).map(|(_, r)| r).product()
}

/// (#1468) Share splits the price feed never listed, kept by hand: `(ticker, the first record line
/// quoted on the new share, new shares per old share)`. Both funds split in October 2026 and the feed
/// shows neither an event nor a restated history, only a bar where the price falls to an 80th or a
/// 100th. Two readers, one list: the chart parser rescales the bars before that step
/// (`fetch::undo_hand_splits`), and `track::adjust_for_splits` restates every record line before the
/// date. The date is a record LINE date, not the bar's: a line holds the close of an earlier session,
/// so the first line on the new share comes a day or two after the split bar, and a bar date here
/// would leave the lines in between on the old share.
/// A fund has one row per venue line the code reads: the record holds LYBK.DE and SP5C.L, and the pool
/// prices the same two share classes on their Paris lines, BNKE.PA and SP5C.PA, which no record line
/// names and which take their sibling's date.
/// A new row is added when the page's Track record names a fund under (#1469), with one more for
/// each other line of that fund the pool reads.
/// (#1471) SRECHA.SW is a row of another kind: the fund split 7 for 1 on 2021-09-01 and the feed put
/// every bar on the new share except the first, December 2009, so the long history opens on a fall to
/// a seventh that no holder saw and the page read 17 years at a loss. The chart parser looks for a
/// step near the row's date, so the row is dated at the first bar on the new share, January 2010,
/// not at the split; no record line is that old, and the record restates nothing for it.
/// (#1473) Five Swiss fund lines are rows of the SRECHA.SW kind. Each fund split in 2024 or 2025, long
/// before the first record line, and the feed lists none of the five splits and restates no bar before
/// them, so the pool read each fund at a loss it never had: SP500S.SW, an S&P 500 fund, read -5.7 %/yr
/// over 10 years, and SMIA.SW -40.6 %/yr. Each row is dated at the first daily bar on the new share, and
/// its ratio is the whole number the daily bars fall by at that bar: SP500S.SW 5.01, 5ESGS.SW 6.01,
/// EURCHA.SW 4.00, WSRIC.SW 2.99, SMIA.SW 3.00. The weekly and monthly bars that hold the step are dated
/// at most 22 days before it, inside the parser's window. SPHC.MI is not a row: its bars stop for ten
/// months in 2020 and come back at 1/2.11 of the price, while the S&P 500 it follows rose 6.96 % between
/// the two bars, so that step is a change of share class at a ratio nothing on file states.
/// (#1492) The second line's 39 rows are stock lines, 38 on Frankfurt or Xetra and one, 3SIL.L, on
/// London. The feed restated no bar before any of their splits, so each line shows a fall at the split
/// that no holder saw, while the US line of the same company, where one is cached, lists the split.
/// Each row is dated at the split and its ratio is the split's, as digrin or bullfincher list it (SEC
/// filings back EWL.DE, CP60.DE and EW1.F 2006; the issuer's notice backs 3SIL.L). EWL.DE is dated at
/// its step bar, 2010-07-01: that thin line held its old price a month past the ex-date, 2010-05-28,
/// outside the parser's window. CP60.DE lists its own split but restated no bar for it, and the row
/// drops that event, so the split is not applied twice. No record line names any of these lines, so
/// the record restates nothing.
const HAND_SPLITS: &[(&str, (i32, u32, u32), f64)] = &[("LYBK.DE", (2026, 10, 28), 80.0), ("BNKE.PA", (2026, 10, 28), 80.0), ("SP5C.L", (2026, 10, 29), 100.0), ("SP5C.PA", (2026, 10, 29), 100.0), ("SRECHA.SW", (2010, 1, 1), 7.0), ("SP500S.SW", (2024, 9, 16), 5.0), ("5ESGS.SW", (2024, 9, 16), 6.0), ("EURCHA.SW", (2024, 9, 13), 4.0), ("WSRIC.SW", (2024, 9, 16), 3.0), ("SMIA.SW", (2025, 6, 23), 3.0),
    ("2S3.F", (2004, 1, 15), 2.0), ("3SIL.L", (2026, 5, 11), 10.0), ("BL8.F", (2004, 8, 24), 2.0), ("BTL.F", (2001, 5, 31), 2.0), ("CHV.DE", (2004, 9, 13), 2.0), ("CP60.DE", (2024, 2, 20), 4.0), ("DAP.DE", (2004, 5, 21), 2.0), ("DAP.DE", (2010, 6, 14), 2.0), ("DO2.DE", (2010, 7, 6), 3.0), ("DUT.F", (2005, 5, 19), 2.0), ("DYH.F", (2000, 7, 20), 2.0), ("EW1.F", (2002, 6, 25), 2.0), ("EW1.F", (2006, 6, 26), 2.0), ("EWL.DE", (2010, 7, 1), 2.0), ("FXI.F", (2000, 10, 17), 2.0), ("GDX.F", (2006, 3, 27), 2.0), ("GRM.DE", (2010, 6, 9), 2.0), ("I5M.F", (2002, 1, 2), 1.5), ("I5M.F", (2004, 7, 1), 1.5), ("I5M.F", (2007, 1, 3), 1.5), ("IDP.DE", (2001, 1, 18), 3.0), ("ILU.DE", (2008, 9, 23), 2.0), ("JHY.F", (2001, 3, 5), 2.0), ("MCX.F", (2002, 4, 9), 2.0), ("MGG.F", (2005, 5, 19), 2.0), ("NKE.DE", (2007, 4, 3), 2.0), ("NTH.F", (2004, 6, 22), 2.0), ("OPC.DE", (2006, 8, 16), 2.0), ("QDI.F", (2001, 6, 1), 2.0), ("QDI.F", (2005, 6, 21), 2.0), ("RME.F", (2000, 4, 3), 2.0), ("SRB.DE", (2005, 10, 24), 2.0), ("SYM.F", (2002, 2, 1), 2.0), ("SYM.F", (2003, 11, 20), 2.0), ("SYM.F", (2004, 12, 1), 2.0), ("TB5.F", (2004, 3, 5), 1.5), ("TB5.F", (2007, 2, 23), 2.0), ("TR4.DE", (2010, 9, 3), 2.0), ("UNP.DE", (2008, 5, 29), 2.0)];

/// (#1468) The [`HAND_SPLITS`] rows of `ticker` in the shape [`split_factor_since`] reads.
pub fn hand_splits(ticker: &str) -> Vec<(NaiveDate, f64)> {
    HAND_SPLITS.iter().filter(|(t, ..)| *t == ticker).filter_map(|&(_, (y, m, d), r)| Some((NaiveDate::from_ymd_opt(y, m, d)?, r))).collect()
}

/// (#424) Put SEC rows' per-share figures on the price series' split basis, in place. Returns whether
/// any row moved.
///
/// A filing states EPS and share counts on the basis of every split effective on or before the day it
/// was filed (ASC 260-10-55-12 restates EPS only for a split before issuance). Yahoo's `close` is divided
/// by EVERY split in `splits`, reverse splits and the spin-off factors it books as splits included. So a
/// 10-K filed before a 10:1 split, divided by an adjusted close, reads ten times too cheap: NFLX 70x in
/// the backtest, and live CVNA's peg_yield 395.9 at P/E 7.5 after its 5:1. Dividing the EPS by
/// `split_factor_since(splits, filed)` is CRSP's cfacpr discipline, and it adds no look-ahead: a split
/// AFTER a cutoff multiplies both sides of every ratio and cancels. Same-filing pairs (eps/prior_eps,
/// shares/prior_shares) move together, so every growth read stays put.
///
/// (#785) Each side divides from its own line's filed date, `eps_filed`/`shares_filed`, falling back to
/// `filed`. A line first filed after a split already states the new basis, so dating it by revenue's
/// filing divided it twice. Dividing by a factor of 1.0 is exact, so an on-time row reads as before.
///
/// shortcut: SEC rows only, told apart by `currency` exactly as the FX arms do. FMP rows carry none, and
/// FMP's history basis is unverified, so they keep the legacy read. Check it before `fund_source: fmp` ships.
pub fn restate_for_splits(rows: &mut [FundRow], splits: &[(NaiveDate, f64)]) -> bool {
    let mut moved = false;
    for r in rows.iter_mut().filter(|r| r.currency.is_some()) {
        let fe = split_factor_since(splits, r.eps_filed.unwrap_or(r.filed));
        let fs = split_factor_since(splits, r.shares_filed.unwrap_or(r.filed));
        moved |= fe != 1.0 || fs != 1.0;
        r.eps = r.eps.map(|v| v / fe);
        r.prior_eps = r.prior_eps.map(|v| v / fe);
        r.shares = r.shares.map(|v| v * fs);
        r.prior_shares = r.prior_shares.map(|v| v * fs);
        if let Some(s) = r.strict.as_deref_mut() {
            restate_for_splits(std::slice::from_mut(s), splits); // (#784) the twin dates its own lines
        }
    }
    moved
}

/// (#425) Listed shares per ordinary share the filer reports on. A 20-F states EPS and share counts per
/// ORDINARY share, and the US listing is an ADS: PDD's cover reads "one American depositary share
/// representing four Class A ordinary shares", so its as-filed EPS over the ADS close read P/E 32.8 for a
/// true ~8.2 and refused it at `growth_max_peg` on a PEG four times too high.
///
/// shortcut: one hand-kept row per ADS whose ratio isn't 1:1 (a census of the live pool on 2026-09-30:
/// PDD alone; ASML, ARM, CCEP, SHOP and TRI are 1:1). A ratio change or a new ADS listing needs a dated
/// row here; the PDD network net reds when its 20-F cover moves.
///
/// (#459) The `tests/adr-pond.csv` rows, each matched on 2026-10-04 by ADR close ÷ (home close × FX)
/// to the 20-F ratio. TSM reads 6.0 on price for a 20-F ratio of 5: the ADR trades at a premium.
///
/// (#786) The ratio in force on `filed`, the day the line was reported: a filing states its per-share
/// lines per ordinary share as they stood then, and a fixed ratio put every older filing on today's.
/// BABA was one share per ADS until its 1:8 subdivision on 2019-07-30, and TM two until its 5:1 split
/// on 2021-10-01. The ADS price didn't move at either, so Yahoo books no split and these dated arms
/// carry the whole step: ×8 and ×10 had read their earlier EPS 8x and 5x too rich. AZN's ADS was half a
/// share from 2015-07-27 until its ordinary shares listed on NYSE directly on 2026-02-02, and Yahoo books
/// both changes as splits (2:1, then 1:2): the 0.5 arm and `restate_for_splits` net to one share there.
pub fn ads_ratio(ticker: &str, filed: NaiveDate) -> f64 {
    let since = |y, m, d| filed >= NaiveDate::from_ymd_opt(y, m, d).unwrap();
    match ticker {
        "TM" if since(2021, 10, 1) => 10.0,
        "TM" => 2.0,
        "BABA" if since(2019, 7, 30) => 8.0,
        "AZN" if since(2015, 7, 27) && !since(2026, 2, 2) => 0.5,
        "BP" => 6.0,
        "TSM" | "HSBC" => 5.0,
        "PDD" | "DEO" => 4.0,
        "HDB" => 3.0,
        "SHEL" | "BHP" | "GSK" => 2.0,
        "SNY" => 0.5,
        _ => 1.0,
    }
}

/// (#425) Put SEC rows' per-share figures on the LISTED share: per-share lines ×ratio, counts ÷ratio.
/// A byte-exact no-op at 1.0. Same-filing pairs move together, so growth and buyback reads stay put.
/// (#786) Each side at the ratio of its own filing (`eps_filed`, `shares_filed`), as the split restate.
pub fn restate_for_ads(rows: &mut [FundRow], ticker: &str) {
    for r in rows.iter_mut() {
        let re = ads_ratio(ticker, r.eps_filed.unwrap_or(r.filed));
        let rs = ads_ratio(ticker, r.shares_filed.unwrap_or(r.filed));
        r.eps = r.eps.map(|v| v * re);
        r.prior_eps = r.prior_eps.map(|v| v * re);
        r.shares = r.shares.map(|v| v / rs);
        r.prior_shares = r.prior_shares.map(|v| v / rs);
    }
}

/// (#425) Undo XBRL scale errors, in place, and return how many rows moved. SEC's 2020-11-19 statement
/// names the defect: a value tagged with the wrong `decimals`/scale, "three additional zeros" or three
/// missing. A row's own identity catches it: net income ÷ EPS is the share count, so when it disagrees
/// with the tagged count by a CLEAN power of 1000 (±2x), one leg is scaled wrong. Census of the cache:
/// 143 counts (MCD 732.3 for 732.3M, HSY-style thousands, SHW's ×1000 high) and 6 EPS (HAL 1,630,000 for
/// 1.63, TX 1950 for 1.95: an earnings yield a million times too rich at those cutoffs).
///
/// Which leg: the one the band says. A count outside 1e7..10^10.5 (NVR-small to NVDA's 24.9B) that the
/// fix brings nearer is the count; otherwise the count is as filed and the EPS takes the fix. A gap that
/// is not a clean power is left alone, never blanked: FNMA/FMCC's net income goes to Treasury's senior
/// preferred, so NI ÷ EPS legitimately runs 200x their count. The prior year follows its own leg: the
/// prior count against this year's always (share counts never move 100x on one basis), the prior EPS
/// only when this row's EPS moved (AIG's real 2018 -0.01 against -6.54 is 654x and clean enough).
pub fn repair_share_scale(rows: &mut [FundRow]) -> usize {
    // the power of 1000 that takes `have` to `want` when that's the whole gap, else 0. NaN (a sign
    // mismatch, a zero) falls through every arm.
    let power = |want: f64, have: f64| {
        let lr = (want / have).log10();
        let k = (lr / 3.0).round();
        match (lr - 3.0 * k).abs() {
            0.0..std::f64::consts::LOG10_2 => k as i32,
            _ => 0,
        }
    };
    let off_band = |shares: f64| {
        let l = shares.log10();
        (7.0 - l).max(l - 10.5).max(0.0)
    };
    let mut moved = 0;
    for r in rows.iter_mut() {
        let before = (r.eps, r.prior_eps, r.shares, r.prior_shares);
        if let (Some(eps), Some(shares), Some(nm), Some(rev)) = (r.eps, r.shares, r.net_margin, r.revenue) {
            let k = power(nm / 100.0 * rev / eps, shares);
            let f = 1000f64.powi(k);
            if off_band(shares * f) < off_band(shares) {
                r.shares = Some(shares * f);
            } else if k != 0 {
                r.eps = Some(eps * f);
                r.prior_eps = r.prior_eps.map(|p| p * 1000f64.powi(power(eps * f, p)));
            }
        }
        if let (Some(s), Some(p)) = (r.shares, r.prior_shares) {
            r.prior_shares = Some(p * 1000f64.powi(power(s, p)));
        }
        moved += usize::from(before != (r.eps, r.prior_eps, r.shares, r.prior_shares));
    }
    moved
}

/// (#426) The share of a row's GAAP EPS that is core: earned by operations, not booked on a mark, a
/// divestiture or a tax-benefit release. ASU 2016-01 runs unrealized equity gains through net income, and
/// Alphabet, the book's #1, carried ~19% of its FY2025 EPS that way. Rouen-So-Wang (JFE 2021): the decile
/// whose GAAP beats core earns 3.5%/yr against 11.9%, the spread in the income-increasing (gains) tail.
///
/// Core pretax is EBIT less interest; the gain is whatever pretax holds above it, and a net income above
/// pretax is a tax benefit. So the factor is min(pretax, EBIT − interest) ÷ max(pretax, net income), at
/// most 1: EPS only ever goes DOWN. Margins throughout, so revenue cancels. None (untouched) without all
/// three lines, on a loss year, and for a bank or insurer (no operating line). Pretax ≤ 0 under a profit
/// reads ≤ 0, and the name drops out as a loss-maker. A #420 filer's EBIT is pretax + interest, so only
/// its tax benefit comes off.
/// shortcut: a gain inside operating income passes as filed, a discontinued-ops gain only comes off where
/// it lifts net income over pretax, a utility's AFUDC and tax credits read as non-core, and one-off losses
/// are never added back. Tag-level NonoperatingIncomeExpense splits are the upgrade if a named row reads wrong.
pub fn core_factor(r: &FundRow) -> Option<f64> {
    let (ni, pre, op) = (r.net_margin?, r.pretax_margin?, r.op_margin?);
    let int = match r.interest_cover {
        Some(c) if c > 0.0 => op / c, // op ÷ (op ÷ interest) = interest, as a margin
        _ => 0.0,
    };
    match ni {
        ..=0.0 => None,
        // a #420 filer's EBIT is pretax + interest rebuilt, so its clean row can land an ulp under 1
        _ => match pre.min(op - int) / pre.max(ni) {
            0.999_999_999.. => Some(1.0),
            f => Some(f),
        },
    }
}

/// (#426) Put every SEC row's EPS on core earnings, in place, and return how many rows moved. The prior
/// year's EPS takes the PRIOR row's factor (period end 300-430 days back), so each same-filing ratio the
/// growth reads divide stays on one basis (#424); with no such row it stays as filed. Not idempotent:
/// `fetch_fundamentals_sec` calls it once.
pub fn strip_noncore(rows: &mut [FundRow]) -> usize {
    let factors: Vec<(NaiveDate, Option<f64>)> = rows.iter().map(|r| (r.period_end, core_factor(r))).collect();
    let mut moved = 0;
    for (r, (_, own)) in rows.iter_mut().zip(&factors) {
        let prior = factors.iter().find(|(end, _)| (300..=430).contains(&(r.period_end - *end).num_days()));
        if let Some(f) = prior.and_then(|p| p.1) {
            r.prior_eps = r.prior_eps.map(|v| v * f);
        }
        if let Some(f) = *own {
            r.eps = r.eps.map(|v| v * f);
            moved += usize::from(f < 1.0);
        }
    }
    moved
}

/// (FX) The price to divide a filer's PER-SHARE figures by, expressed in the filer's REPORTING currency.
///
/// Returns `close_native` completely UNCHANGED when the listing already trades in that currency — the
/// overwhelming case (every US 10-K filer) — so the validated earnings_yield / peg_yield path is
/// bit-for-bit identical and no FX rate is fetched or applied at all. That exactness is the point: any
/// drift here would move `scoring_regression_pin` and silently re-rank names the backtest already graded.
///
/// Only a genuine mismatch converts, and it routes through EUR because that is the one rate a Quote
/// already carries: `price_eur / eur_per_reporting`. Going via `price_eur` also absorbs pence-quoted LSE
/// listings for free — `price_eur` already has the GBp÷100 scale applied while `close_native` does not.
///
/// None when the mismatch can't be resolved, so a price-joined factor None-outs (neutral) instead of
/// dividing EUR earnings by a USD price — a ~1.17x error that would look entirely plausible in the
/// output. That is the Item 16 trap, and silence is the only safe failure here.
///
/// Rates are "EUR per 1 unit", the convention `fetch::eur_rate` already returns (and which already folds
/// the GBp÷100 pence scale in), so EUR is only ever an intermediate hop — never a currency either side
/// has to be in. Pure so the identity below is unit-tested rather than assumed.
pub fn convert_price(close_native: f64, from: &str, to: &str, eur_from: Option<f64>, eur_to: Option<f64>) -> Option<f64> {
    if !needs_fx(from, to) {
        return Some(close_native); // same books -> EXACT: no rate, no multiply, no rounding
    }
    match (eur_from, eur_to) {
        (Some(a), Some(b)) if b > 0.0 && a > 0.0 => Some(close_native * a / b),
        _ => None, // unknown rate -> caller must drop the ratio, never guess it
    }
}

/// (#491) `quality_return` on core earnings: ROE, ROA and the net margin all divide the same net income,
/// so each takes the row's `core_factor` (#426), the share the PEG's EPS keeps. A mark on a stake
/// (Alphabet's SpaceX and Anthropic gains) or a tax release stops reading as quality of capital. No
/// factor (a bank, an insurer, a loss year, no pretax line) scores as filed. Both lanes call this.
pub fn core_quality(r: &FundRow) -> Option<f64> {
    let f = core_factor(r).unwrap_or(1.0);
    let core = |v: Option<f64>| v.map(|v| v * f);
    quality_return(core(r.roe), core(r.roa), core(r.net_margin))
}

/// The quality-of-capital level to SCORE and DISPLAY: return on equity when equity is positive,
/// return on assets when it is not, None when neither is usable.
///
/// ROE is only meaningful when stockholders' equity is positive. Buyback-heavy filers (HCA, HLT) run
/// NEGATIVE equity, turning a profitable year into a fake "-113%" (NI +$1.5B ÷ equity -$4B) that read
/// as a plausible printed number. Equity's sign isn't carried on the row, but net income's is
/// (net margin), and NI÷equity flips sign exactly when equity < 0 — so a meaningful ROE must share net
/// income's sign. That also catches the double-negative fake (loss year + negative equity => ROE > 0).
///
/// Suppressing it was the old behaviour and left HCA with a blank quality column despite 15 years of
/// statements; the ROA fallback replaces the meaningless ratio with a meaningful one instead of a hole.
/// ROA runs lower than ROE by construction (assets > equity for any levered filer), so a name landing
/// here earns systematically less quality credit — deliberate, and the reason it isn't a free upgrade.
///
/// ONE fn because both lanes must agree: the live screen (fetch.rs) and the backtest (fund_factors).
/// A live-only filter is exactly the train-serve skew that let the factor sweep measure negative-equity
/// fakes the live path rejects.
///
/// (#42) The sign test alone misses the other half: equity that is POSITIVE but has been bought back
/// down to a rounding error. Colgate reports ROE +3948% on ROA 13.1% — its equity is 0.33% of assets —
/// and every sign test passes it. The discriminator is the EQUITY MULTIPLIER, ROE/ROA = assets/equity,
/// not the ROE LEVEL: measured across the 447 cached filers with a positive ROE, AAPL's +152% is a
/// 4.9x multiplier (p78, ordinary) on a genuinely elite 31.2% ROA, the SAME multiplier as ITW's
/// unremarkable +95%. Level conflates "earned a lot on its assets" with "has no equity left", so a
/// level rule flags AAPL and APP (3.4x) while passing BA (+41% on 31x) and AMP (+54% on 29x).
///
/// KNOWN MISFIRE, accepted deliberately: balance-sheet businesses live in the same multiplier band and
/// are not artifacts — IBKR 37.9x, AMP 29.2x, PFG 28.7x, MET 26.2x, PRU 23.9x. For a broker or insurer
/// the leverage IS the business, ROE is the right measure, and ROA is ~0.5% by construction, so they
/// land on a denominator that understates them. Nothing separates them from Colgate without sector
/// data, which this path does not carry (`sector_matches` reads the NAME string, not a sector field).
/// ROA understates them; it does not lie about them, which is the trade taken here.
pub fn quality_return(roe: Option<f64>, roa: Option<f64>, net_margin: Option<f64>) -> Option<f64> {
    // Both tests answer "is equity a credible denominator". Unjudgeable never blocks: no ROA means the
    // multiplier can't be computed (the FMP path fills no ROA at all), so the sign test decides alone.
    let credible = |r: f64| {
        net_margin.is_none_or(|nm| (r >= 0.0) == (nm >= 0.0))
            && !roa.is_some_and(|a| a > 0.0 && r / a >= MAX_EQUITY_MULT)
    };
    match roe {
        Some(r) if credible(r) => Some(r),
        _ => roa, // no ROE, a sign-inconsistent one, or a collapsed denominator -> return on ASSETS
    }
}

/// (#42) assets/equity above which equity stops being a credible denominator for ROE. 20x = equity
/// under 5% of assets; p97 of the positive-ROE filers cached here, and the gap between the artifacts
/// (CL 302x, LYV 84x, COR 51x, GDDY 37x, BA 31x, IT 25x, VRSK 20x) and the ordinary names below it.
/// A constant, not a knob: `fund_factors` takes no tuning, so a knob costs its signature and every
/// caller, and this is an accounting fact rather than a preference. Promote it if a sweep wants it.
pub const MAX_EQUITY_MULT: f64 = 20.0;

/// (#43) Return on INVESTED capital, pre-tax: EBIT ÷ (equity + net debt), %.
///
/// The one thing `quality` structurally cannot be. ROE divides by equity ALONE, so leverage inflates it:
/// a 3x-levered 35% ROE is a ~12% ROIC business. Over a 20-year hold a company's compounding rate
/// converges on the return it earns on ALL the capital it employs, borrowed included — and the
/// discriminating band is exactly where `quality_cap: 40` still resolves detail, since above that
/// ceiling every name already scores identically.
///
/// Reconstructed from levels already cached, so no refetch and no cache-key bump:
/// ```text
///   ebit   = op_margin/100 x revenue
///   ni     = net_margin/100 x revenue
///   equity = ni / (roe/100)     <- signed right by construction: a loss-maker has ni<0 AND roe<0, so
///                                  equity comes out POSITIVE. Genuine negative equity is the case where
///                                  those two signs DISAGREE, which is what makes this reconstruction
///                                  worth more than a sign test.
///   ic     = equity + net_debt
/// ```
///
/// PRE-TAX deliberately. A flat tax rate is a constant multiplier, and a constant multiplier cannot
/// reorder a ranking — only the term's weight/cap would absorb it. The assumption buys nothing measurable,
/// so it is not made.
///
/// UNKNOWN OR NON-POSITIVE INVESTED CAPITAL -> EBIT/ASSETS, the same shape `quality_return` uses for
/// ROE -> ROA. 18 of the 395 EBIT-computable filers cached here have bought back or leased their way to
/// invested capital <= 0 (BKNG, PM, MAR, YUM, DPZ, HLT, LVS, VRSN, CRWD, FTNT, ZS, TEAM, ALNY, CAH, DVA,
/// LYV, NRG, RF) — precisely the capital-light compounders this factor exists to find, so None-ing them
/// out would be backwards. Assets is a denominator that cannot go non-positive.
///
/// Reads NOTHING from `FundRow::roic`: that field is FMP-premium and has no assignment anywhere in the
/// tree, so it is None for every row the SEC path builds. Folding a filer-reported AFTER-tax ROIC into a
/// derived PRE-tax series would put two scales in one factor and re-rank on which feed happened to cover
/// a name. Derive for everyone or nobody.
///
/// COVERAGE: 395 of 509 cached filers. The 114 misses are banks, insurers and REITs, which file no
/// operating margin -> no EBIT under any denominator. ROIC is not meaningful for them anyway (their
/// capital structure IS the business); they keep scoring on the ROE-based `quality`, which still runs for
/// all 509. No credibility multiplier like `MAX_EQUITY_MULT` here: only 6 names clear 150%, and a bar
/// that cut MCK's artifact (1,639% on invested capital = 0.5% of assets) would take DECK (213% on 16%)
/// with it, which is genuinely capital-light. Every `growth_fund_extra` term carries its own `cap`, which
/// already clamps both to the same value as any excellent business.
pub fn roic_return(
    revenue: Option<f64>,
    op_margin: Option<f64>,
    net_margin: Option<f64>,
    roe: Option<f64>,
    roa: Option<f64>,
    net_debt: Option<f64>,
) -> Option<f64> {
    let rev = revenue?;
    let ebit = op_margin? / 100.0 * rev;
    let ni = net_margin? / 100.0 * rev;
    // A 0 in either return is a division by ZERO, not a zero return — filter, never fabricate.
    let ic = match (roe.filter(|r| *r != 0.0), net_debt) {
        (Some(r), Some(nd)) => Some(ni / (r / 100.0) + nd),
        _ => None, // a missing leg means invested capital is UNKNOWN, which lands on the same branch as dead
    };
    let denom = match ic {
        Some(ic) if ic > 0.0 => ic,
        _ => {
            let assets = ni / (roa.filter(|a| *a != 0.0)? / 100.0);
            (assets > 0.0).then_some(assets)? // signs disagreeing = bad data, not a business
        }
    };
    let roic = ebit / denom * 100.0;
    roic.is_finite().then_some(roic)
}

/// (FX) The rate in force ON `date`: the latest quote at or BEFORE it, never after. None before the
/// series starts, so an early cutoff drops its price-joined factors instead of borrowing a later rate.
///
/// The direction IS the whole function. `.range(date..).next()` would hand a 2016 cutoff a 2016-or-later
/// rate — look-ahead, in the one lane that exists to have none — and the two spellings differ by four
/// characters while producing plausible numbers either way. Hence pure, named, and pinned by a test.
pub fn rate_as_of(series: &BTreeMap<NaiveDate, f64>, date: NaiveDate) -> Option<f64> {
    series.range(..=date).next_back().map(|(_, r)| *r)
}

/// (Item 19) As-of earnings yield = EPS ÷ price, in % — a VALIDATABLE valuation level (high = cheap), the
/// honest counterpart to the live-only `pe_ratio` damp (which is backtest-blind). Computed in the
/// backtest from the native as-of close + native EPS (same currency, so the ratio is clean). Live it divides
/// by the native close converted to the statements' currency, never `price_eur`, so there is no currency
/// skew (the Item 16 trap); (#1345) the `ey_pct` term ranks it on the live page. None on a missing EPS or a non-positive price (no div-by-zero,
/// no garbage ratio).
pub fn earnings_yield(eps: Option<f64>, price: f64) -> Option<f64> {
    match eps {
        Some(e) if price > 0.0 => Some(e / price * 100.0),
        _ => None,
    }
}

/// (#147) The inverse of [`earnings_yield`] — an as-of P/E from a yield in %.
///
/// EXISTS BECAUSE THE BACKTEST WAS P/E-BLIND. `quote.pe_ratio` appeared ZERO times in
/// `commands/backtest.rs`, so `picks::value_factor` returned 1.0 on every walk-forward row and both
/// terms that read it were graded as different functions than the ones that ship live: the re-rating
/// leg of the expected-return term (retired (#818)) was identically 0 (found by (#145)), and (#1) zeroed
/// `growth_value_weight` for exactly that reason. The loop already computes the yield at
/// `backtest.rs`'s cutoff; this is the one conversion that was missing.
///
/// A RATIO IS CURRENCY-NEUTRAL, which is what makes this honest where `ev_ebitda_yield` had to stay
/// probe-only. `backtest.rs` computes the yield from an as-of close restated into the FILER's
/// currency so it matches the EPS beside it — and since both legs are then in that one currency, the
/// quotient is the same number the quote currency would have given. No rate is applied here and none
/// is needed.
///
/// Non-positive yields answer `None`, not a negative P/E: a loss-maker has no meaningful multiple,
/// and inventing one would put a "cheap" name at the top of the very lane this feeds. Mirrors
/// [`peg_yield_from_pe`], which does the opposite conversion with the same `100.0 /` constant.
pub fn pe_from_earnings_yield(ey: Option<f64>) -> Option<f64> {
    ey.filter(|&y| y > 0.0).map(|y| 100.0 / y)
}

/// (EV/EBITDA probe) As-of EBITDA yield = EBITDA ÷ enterprise value, in % — the capital-structure-neutral
/// cousin of `earnings_yield`. EV = market cap + net debt = shares·price + net_debt. PROBE-ONLY, same
/// currency discipline as earnings_yield: computed in the backtest from the native as-of close + native
/// SEC levels (clean ratio), left None by the live path (EUR price vs USD levels would skew). None unless
/// EBITDA is POSITIVE (EV/EBITDA is meaningless for a loss-maker — a negative multiple isn't "cheap", so
/// it None-outs rather than fabricating a signal), shares are positive, and EV ends up positive.
/// shortcut: net_debt None (rare — cash is the SEC anchor) degrades EV to market-cap only; the leverage
/// leg simply drops for that name. Tighten to require net_debt only if the probe shows an edge worth it.
/// (#408) Nothing here is EBITDA-specific: any positive level over EV. FCF/EV and sales/EV reuse it.
/// shortcut: a negative FCF is None, so cash burners leave the FCF row instead of ranking last.
/// (#409) net_debt None makes EV = market cap, so `book_yield` is book ÷ mcap; negative book is None.
pub fn ev_ebitda_yield(ebitda: Option<f64>, shares: Option<f64>, net_debt: Option<f64>, price: f64) -> Option<f64> {
    match (ebitda, shares) {
        (Some(e), Some(sh)) if e > 0.0 && sh > 0.0 && price > 0.0 => {
            let ev = sh * price + net_debt.unwrap_or(0.0);
            (ev > 0.0).then_some(e / ev * 100.0)
        }
        _ => None,
    }
}

/// (#410) A level over market cap, in %, SIGN KEPT: `ev_ebitda_yield` without its positive-level guard
/// or its net-debt leg. Net payout needs the sign, because a net issuer is the factor's bottom, not a
/// missing value. None only when a leg is missing or the cap is not positive.
pub fn cap_yield(level: Option<f64>, shares: Option<f64>, price: f64) -> Option<f64> {
    let (l, cap) = (level?, shares? * price);
    (cap > 0.0).then_some(l / cap * 100.0)
}

/// (PEG probe) 1/PEG as a higher-is-better "yield" so it slots into the same sweep as earnings_yield:
/// PEG = (P/E) ÷ CAGR, so 1/PEG = (eps/price)·CAGR = `earnings_yield` · CAGR (unit-consistent with the
/// textbook PEG, where growth is the % NUMBER). peg_yield == 100 ⇔ PEG == 1; > 100 ⇔ PEG < 1, i.e. higher =
/// cheaper for its growth. THE SHIPPED growth-lane fund tilt since 2026-07-25 (receipt (#3) in
/// tests/ci-settings.yaml): standalone wide 12y n=1489 rho +0.14 edge +291.7 OOS +0.16|+0.13, beating the
/// previous earnings_yield tilt on all four dials. Same native-close discipline as earnings_yield, now
/// applied on BOTH sides (backtest loop + live enrich) so train and serve compute one number.
/// None unless earnings_yield is POSITIVE (a loss-maker isn't "cheap for growth" — no fabricated
/// signal) AND CAGR is positive (negative growth makes PEG sign-nonsense). Deliberately mirrors the
/// EV/EBITDA loss-maker None-out. Those two None-outs are why "rank PEG < 0 higher" is unimplementable
/// here by design, not by omission: a negative PEG needs negative earnings, and this returns None there.
/// NOTE the SCALE before touching `growth_fund_cap`: ~0-500, vs ~0-15 for earnings_yield.
pub fn peg_yield(eps: Option<f64>, cagr: Option<f64>, price: f64) -> Option<f64> {
    let ey = earnings_yield(eps, price).filter(|&y| y > 0.0)?; // eps>0 (earnings_yield itself allows eps<0)
    let g = cagr.filter(|&g| g > 0.0)?;                        // %/yr; negative growth -> PEG meaningless
    Some(ey * g)
}

/// Same peg_yield, entered from a P/E instead of eps+price — the form a FUND's look-through valuation
/// arrives in (`parse_fund_pe` reads `topHoldings.equityHoldings.priceToEarnings`; there is no per-share
/// EPS for a basket). eps = 100/pe at a notional price of 100 reproduces `earnings_yield` exactly, so
/// both None-outs above (non-positive earnings, non-positive growth) stay shared rather than re-derived
/// — which is the whole point of routing through `peg_yield` instead of writing `100.0 / pe * cagr` here.
pub fn peg_yield_from_pe(pe: f64, cagr: Option<f64>) -> Option<f64> {
    peg_yield((pe > 0.0).then(|| 100.0 / pe), cagr, 100.0)
}

/// (#416) Sustainable growth = ROE · retention, %/yr: what a firm can compound out of its own earnings.
/// Retention is NET-PAYOUT retention, 1 − (dividends + buybacks − issuance) ÷ net income, clamped to
/// [0, 1]: a name returning more than it earns retains nothing, a net issuer retains everything.
/// shortcut: the rows carry net payout, not dividends alone, so buybacks count as payout (Boudoukh's
/// total-payout reading). None on a missing leg or a non-positive net income (no ratio to take).
pub fn sgr_pct(f: &FundFactors) -> Option<f64> {
    let ni = f.net_margin? * f.revenue_ttm? / 100.0;
    if ni <= 0.0 {
        return None;
    }
    Some(f.roe? * (1.0 - f.payout_ttm? / ni).clamp(0.0, 1.0))
}

/// (#416) Earnings-yield CAGR, %/yr, from an EPS CAGR and a price CAGR over one window:
/// (1 + g_eps) ÷ (1 + g_price) − 1. Positive = earnings outgrew price, the multiple CONTRACTED: the
/// negated "intangible return" Daniel-Titman (JF 2006) find reverses. None on a missing leg.
pub fn ey_cagr(eps_cagr: Option<f64>, price_cagr: Option<f64>) -> Option<f64> {
    let q = (1.0 + eps_cagr? / 100.0) / (1.0 + price_cagr? / 100.0);
    q.is_finite().then_some((q - 1.0) * 100.0)
}

/// One fiscal year of an income statement, rolled up from the quarterly `FundRow`s — the `report`
/// command's display row. Margins are %, revenue/eps in native units. `quarters` < 4 = an incomplete
/// fiscal year (most-recent partial, or a non-December fiscal-year-end straddling the calendar split);
/// the print layer flags it so a half-year isn't misread as a revenue cliff.
#[derive(Clone, Debug, PartialEq)]
pub struct AnnualReport {
    pub year: i32,
    pub revenue: f64,
    pub gross_margin: Option<f64>,
    pub op_margin: Option<f64>,
    pub net_margin: Option<f64>,
    pub eps: Option<f64>,
    pub shares: Option<f64>,          // diluted weighted-avg shares outstanding for the FY (mean of the year's rows) — feeds the buyback column
    // prior-FY eps/shares as the SAME filing stated them (see `FundRow::prior_eps`), carried up from
    // the year's LAST row. The YoY denominators, immune to splits and restatements. SEC-only: the FMP
    // path leaves them None, and its rows are quarterly anyway, so a prior there would be a prior
    // QUARTER — the wrong comparison entirely. None -> callers fall back to the previous AnnualReport.
    pub prior_eps: Option<f64>,
    pub prior_shares: Option<f64>,
    pub quarters: usize,
}

/// Roll the quarterly `FundRow`s up to one row per fiscal year for the `report` view. Newest year
/// first. Annual revenue = Σ quarter revenue; annual EPS = Σ quarter eps (None if no quarter reports
/// it); each annual margin = the REVENUE-WEIGHTED mean of the quarter margins, which equals
/// Σ(profit)/Σ(revenue) exactly (a quarter's margin% is profit/revenue), so no absolute profit line is
/// needed. A quarter missing a margin (or revenue) just drops out of that margin's weighting, never
/// fabricating a 0. shortcut: groups by `period_end.year()` — a non-Dec fiscal year can straddle the
/// calendar split; the `quarters` count exposes it, true fiscal-period grouping deferred until it bites.
pub fn annual_rollup(rows: &[FundRow]) -> Vec<AnnualReport> {
    let mut by_year: BTreeMap<i32, Vec<&FundRow>> = BTreeMap::new();
    for r in rows {
        by_year.entry(r.period_end.year()).or_default().push(r);
    }
    by_year
        .into_iter()
        .rev() // newest year first
        .map(|(year, qs)| {
            let revenue: f64 = qs.iter().filter_map(|r| r.revenue).sum();
            // revenue-weighted margin: Σ(margin·rev)/Σ(rev) over quarters that carry BOTH
            let wmargin = |pick: fn(&FundRow) -> Option<f64>| {
                let (num, den) = qs.iter().copied().fold((0.0, 0.0), |(n, d), r| match (pick(r), r.revenue) {
                    (Some(m), Some(rev)) => (n + m * rev, d + rev),
                    _ => (n, d),
                });
                (den > 0.0).then(|| num / den)
            };
            let eps_vals: Vec<f64> = qs.iter().filter_map(|r| r.eps).collect();
            // shares is a LEVEL, not a flow: MEAN the year's rows (don't sum). SEC gives 1 annual row/yr
            // -> mean = that value; FMP gives ~4 quarters of per-quarter weighted-avg diluted -> their mean
            // approximates the annual weighted-avg diluted share count. Good enough for a display column.
            let share_vals: Vec<f64> = qs.iter().filter_map(|r| r.shares).collect();
            let newest = qs.iter().copied().max_by_key(|r| r.period_end);
            AnnualReport {
                year,
                revenue,
                gross_margin: wmargin(|r| r.gross_margin),
                op_margin: wmargin(|r| r.op_margin),
                net_margin: wmargin(|r| r.net_margin),
                eps: (!eps_vals.is_empty()).then(|| eps_vals.iter().sum::<f64>()),
                shares: (!share_vals.is_empty()).then(|| share_vals.iter().sum::<f64>() / share_vals.len() as f64),
                // from the year's LAST period end — for SEC that is the single annual row, so these are
                // its own filing's comparatives verbatim.
                prior_eps: newest.and_then(|r| r.prior_eps),
                prior_shares: newest.and_then(|r| r.prior_shares),
                quarters: qs.len(),
            }
        })
        .collect()
}

/// (#395) The newest COMPLETE fiscal year's index — see [`income_snapshot`] for what "complete" means.
/// Shared so the MCAP share count reads the very year the snapshot's columns describe.
pub fn newest_fy_idx(annual: &[AnnualReport]) -> Option<usize> {
    annual.iter().position(|a| a.quarters == 1 || a.quarters >= 4)
}

/// The screen table's income-statement snapshot: (rev_yoy %, eps_yoy %, net_margin %, buyback %) of the
/// newest COMPLETE fiscal year, each vs the next-older year — the same math the `report` rows print, so
/// the two views can't disagree. "Complete" mirrors report's `*` mark: 1 quarter = an annual filing (SEC
/// rolls a fiscal year into one row), 4+ = a full quarterly year; 2-3 = genuinely partial, skipped so
/// a half-year isn't misread as a revenue cliff. YoY needs the older row too: last year in the data
/// has nothing to compare against -> that component is None, never 0. `buyback` is the net share-count
/// change sign-flipped (shares SHRANK -> positive = buying back = tax-deferred capital return).
pub fn income_snapshot(annual: &[AnnualReport]) -> Option<(Option<f64>, Option<f64>, Option<f64>, Option<f64>)> {
    let idx = annual.iter().position(|a| a.quarters == 1 || a.quarters >= 4)?;
    let a = &annual[idx];
    let older = annual.get(idx + 1);
    let rev_yoy = older.filter(|o| o.revenue > 0.0).map(|o| (a.revenue / o.revenue - 1.0) * 100.0);
    // Both per-share columns read the PRIOR YEAR OFF THE SAME FILING, so a split (comparatives
    // restated) and an issuance (comparatives untouched) come out as what they are instead of both
    // reading as a +200% share explosion. TPL: 69,059,252 -> 69,027,492 is a 0.05% buyback, not a
    // 3-for-1; COF's 383.6M -> 541.3M stays the real 41% dilution it is, and its EPS drop stops
    // being suppressed. Only when the filing carried no comparative do we fall back to the previous
    // AnnualReport plus the old |Δ|>40% guard.
    let eps_yoy = match a.prior_eps {
        Some(p) => yoy_pct(a.eps, Some(p)),
        None => eps_yoy_split_safe(a.eps, older.and_then(|o| o.eps), a.shares, older.and_then(|o| o.shares)),
    };
    let buyback = match a.prior_shares {
        Some(p) => yoy_pct(a.shares, Some(p)).map(|d| -d),
        None => match (a.shares, older.and_then(|o| o.shares)) {
            (Some(c), Some(p)) if p > 0.0 => Some((c / p - 1.0) * 100.0).filter(|d| d.abs() <= 40.0).map(|d| -d),
            _ => None,
        },
    };
    Some((rev_yoy, eps_yoy, a.net_margin, buyback))
}

/// Percent change between two values, None unless both are present and the base is non-zero.
/// (#602) A negative base (a loss year) is measured over its size: EPS -2 -> -1 is +50%, -1 -> -3 is
/// -200% and -1 -> +1 is +200%. `c / p - 1` flipped all three (-50%, +200%, -200%), in the EPS-YoY
/// column and in the fund sweep's `eps_yoy` candidate.
pub fn yoy_pct(now: Option<f64>, prior: Option<f64>) -> Option<f64> {
    match (now, prior) {
        (Some(c), Some(p)) if p > 0.0 => Some((c / p - 1.0) * 100.0),
        (Some(c), Some(p)) if p < 0.0 => Some((c - p) / -p * 100.0),
        _ => None,
    }
}

/// FALLBACK ONLY, for a row whose filing carried no comparative. EPS growth (%) between two
/// consecutive fiscal years taken from DIFFERENT filings, nulled when the share count jumped more than
/// 40% in the same step. Those two values sit on whatever share basis each filing was written on, so
/// the 40% share move is the only available hint that the bases differ — a crude proxy that cannot
/// tell a split from an acquisition and blanks both. Prefer `FundRow::prior_eps`, which removes the
/// question by reading both numbers off one income statement; this remains for the first year of
/// coverage and the FMP path. No share data -> nothing to judge -> keep the value (absence of a
/// disqualifying signal is not itself disqualifying — same stance as `quality_return`).
/// Shared by `income_snapshot` (the screen column) and report's annual table so the two views, which
/// read the same un-adjusted rows, cannot print contradictory verdicts side by side.
pub fn eps_yoy_split_safe(
    eps: Option<f64>,
    prior_eps: Option<f64>,
    shares: Option<f64>,
    prior_shares: Option<f64>,
) -> Option<f64> {
    let split = match (shares, prior_shares) {
        (Some(c), Some(p)) if p > 0.0 => ((c / p - 1.0) * 100.0).abs() > 40.0,
        _ => false,
    };
    yoy_pct(eps, prior_eps).filter(|_| !split)
}

/// Compact number for money-scale displays: 2.34T / 391.0B / 25.6M / 1.5K, plain below. Tier on |v|,
/// sign kept. Shared by `report`'s annual table and the screen fundamentals footer.
pub(crate) fn humanize(v: f64) -> String {
    let a = v.abs();
    if a >= 1e12 {
        format!("{:.2}T", v / 1e12)
    } else if a >= 1e9 {
        format!("{:.1}B", v / 1e9)
    } else if a >= 1e6 {
        format!("{:.1}M", v / 1e6)
    } else if a >= 1e3 {
        format!("{:.1}K", v / 1e3)
    } else {
        format!("{v:.0}")
    }
}

/// (B) One-line fundamentals trajectory for screen's footer: the newest ≤5 COMPLETE fiscal years
/// (income_snapshot's completeness rule) as an oldest→newest revenue chain, plus the net-margin move
/// and EPS CAGR over the same window. The human "is the growth real, or one good year?" view —
/// DISPLAY-ONLY: every multi-year fundamental measured null as a rank input (fund-lane audit).
/// None with <2 complete years (no trajectory to show). EPS CAGR only when both endpoints are
/// profitable (a loss endpoint makes the ratio meaningless).
pub fn annual_brief(annual: &[AnnualReport]) -> Option<String> {
    let mut years: Vec<&AnnualReport> =
        annual.iter().filter(|a| a.quarters == 1 || a.quarters >= 4).take(5).collect();
    if years.len() < 2 {
        return None;
    }
    years.reverse(); // rollup is newest-first; a trajectory reads oldest→newest
    let (first, last, n) = (years[0], years[years.len() - 1], years.len());
    let chain = years.iter().map(|a| humanize(a.revenue)).collect::<Vec<_>>().join("→");
    let mut out = format!("rev {n}y {chain}");
    if first.revenue > 0.0 && last.revenue > 0.0 {
        let cagr = ((last.revenue / first.revenue).powf(1.0 / (n - 1) as f64) - 1.0) * 100.0;
        out.push_str(&format!(" ({cagr:+.0}%/yr)"));
    }
    if let (Some(a), Some(b)) = (first.net_margin, last.net_margin) {
        out.push_str(&format!(" · net {a:.0}%→{b:.0}%"));
    }
    // EPS CAGR, CHAINED over each year's own same-filing ratio — same reasoning as `fund_factors`.
    // End-to-end this leg spanned splits un-adjusted (NVDA's 2024 10:1 read as flat EPS growth), which
    // is why it used to demand a "verifiable" share history: every adjacent year present and no step
    // over 40%. That test blanked the leg for every splitter AND for Alphabet, whose pre-2022 counts
    // are per share class so the undimensioned tag is None. The chain needs neither — a restated
    // comparative IS the split adjustment.
    let steps: Vec<f64> = years
        .iter()
        .skip(1) // the oldest year's own prior sits outside the window
        .filter_map(|a| match (a.eps, a.prior_eps) {
            (Some(e), Some(p)) if e > 0.0 && p > 0.0 => Some(e / p),
            _ => None,
        })
        .collect();
    if steps.len() == n - 1 {
        let cagr = (steps.iter().product::<f64>().powf(1.0 / (n - 1) as f64) - 1.0) * 100.0;
        out.push_str(&format!(" · eps {cagr:+.0}%/yr"));
    } else if let (Some(a), Some(b)) = (first.eps, last.eps) {
        // no comparatives (FMP rows, or a filer that prints none) -> endpoint read behind the old
        // verifiable test. A missing count is not "no split", so an absent leg still blanks it.
        let verifiable = years.windows(2).all(|w| match (w[0].shares, w[1].shares) {
            (Some(p), Some(c)) if p > 0.0 => (c / p - 1.0).abs() <= 0.4,
            _ => false,
        });
        if a > 0.0 && b > 0.0 && verifiable {
            let cagr = ((b / a).powf(1.0 / (n - 1) as f64) - 1.0) * 100.0;
            out.push_str(&format!(" · eps {cagr:+.0}%/yr"));
        }
    }
    Some(out)
}

/// Pick ONE named as-of factor out of `FundFactors` for the growth lane's fund tilt. The name comes
/// from config (`growth_fund_factor`), so the user can route whichever factor the `backtest … fund`
/// probe shows predicts best WITHOUT a recompile. An unknown name -> None (neutral) so a typo degrades
/// to the price-only score instead of panicking. Keep this match in sync with `FundFactors` and the
/// `report_fund_lane` probe list so the backtest and the live screen always weigh the SAME factor.
pub fn select_fund_factor(f: &FundFactors, name: &str) -> Option<f64> {
    match name {
        "rev_cagr" => f.rev_cagr,
        "rev_accel" => f.rev_accel,
        "gross_margin" => f.gross_margin,
        "op_margin" => f.op_margin,
        "margin_trend" => f.margin_trend,
        "eps_growth" => f.eps_growth,
        "rev_yoy" => f.rev_yoy,     // (REV-YoY) 1y top-line growth — the printed column, not the multi-year CAGR
        "eps_yoy" => f.eps_yoy,     // (EPS-YoY) 1y bottom-line growth off the same-filing comparative
        "net_margin" => f.net_margin, // (NET%) margin LEVEL below the line; op_margin is the above-the-line twin
        "roe" => f.roe,                                   // RAW ROE (SEC feed; FMP free tier = None) — includes the negative-equity fakes; kept selectable only so the sweep's two rows stay comparable
        "quality" => f.quality,                           // quality of capital as the score reads it: ROE, or ROA where equity is negative
        "roic" => f.roic,                                 // (#43) pre-tax EBIT ÷ (equity + net debt) — `quality` without the leverage inflation. Exposed for `growth_fund_extra` to price; unweighted until measured
        "insider_net_buys_90d" => f.insider_net_buys_90d, // (Item 4) SEC Form-4 conviction, `backtest … insider`
        "earnings_yield" => f.earnings_yield,             // (Item 19) as-of valuation; live fill only when selected as the fund factor
        "ebitda_yield" => f.ebitda_yield,                 // (EV/EBITDA) capital-structure-neutral valuation; PROBE-ONLY (None live)
        "peg_yield" => f.peg_yield,                        // (PEG) 1/PEG = earnings_yield · CAGR, cheap-for-growth; THE SHIPPED live tilt (2026-07-25)
        "buyback_yield" => f.buyback_yield,               // as-of 1y share-count shrink (+ = buying back); backtest-testable candidate
        "fcf_margin" => f.fcf_margin,                     // (round 107) survival: cash generation
        "interest_cover" => f.interest_cover,             // (round 107) survival: debt-service headroom
        "net_cash_rev" => f.net_cash_rev,                 // (round 107) survival: balance-sheet cushion
        "margin_stability" => f.margin_stability,         // (round 109) cyclical detector: −std(net_margin)
        "accrual_gap" => f.accrual_gap,                   // (P2) −(earnings − cash earnings)/|earnings|: how cash-backed the profit is
        "asset_growth" => f.asset_growth,                 // (P3) −CAGR of total assets: how fast the balance sheet is being expanded
        "gp_assets" => f.gp_assets,                       // (#405) gross profit ÷ total assets (Novy-Marx): measured, unweighted
        "cf_assets" => f.cf_assets,                       // (#407) free cash flow ÷ total assets (Ball et al.): measured, unweighted
        "noa" => f.noa,                                   // (#411) −(net debt + book) ÷ total assets (HHTZ): measured, unweighted
        "op_leverage" => f.op_leverage,                   // (#411) operating costs ÷ total assets (Novy-Marx): measured, unweighted
        "mscore" => f.mscore,                             // (#412) Beneish M-score, negated: measured, unweighted
        "sbc" => f.sbc,                                   // (#412) −stock-based comp ÷ revenue: measured, unweighted
        "goodwill" => f.goodwill,                         // (#412) −goodwill ÷ assets: measured, unweighted
        "org_cap" => f.org_cap,                           // (#413) organization capital ÷ assets: measured, unweighted
        "int_yield" => f.int_yield,                       // (#413) intangible-adjusted book ÷ market cap: measured, unweighted
        "rev_stability" => f.rev_stability,               // (#407) −std of YoY revenue growth (Mohanram G5): measured, unweighted
        "fcf_ev_yield" => f.fcf_ev_yield,                 // (#408) FCF ÷ EV: measured, unweighted
        "sales_ev_yield" => f.sales_ev_yield,             // (#408) revenue ÷ EV: measured, unweighted
        "value_composite" => f.value_composite,           // (#408) same-date percentile mean of 4 yields
        "book_yield" => f.book_yield,                     // (#409) book ÷ market cap: measured, unweighted
        "small_pct" => f.small_pct,                       // (#409) same-date size percentile, high = small
        "ey_pct" => f.ey_pct,                             // (#1341) same-date earnings_yield percentile, high = cheap
        "mom61_pct" => f.mom61_pct,                       // (#1348) same-date 6-1 return percentile, high = winner
        "rnd_pct" => f.rnd_pct,                           // (#1351) same-date rnd_yield percentile, high = R&D-rich
        "rnd_yield" => f.rnd_yield,                       // (#410) R&D ÷ market cap: measured, unweighted
        "payout_yield" => f.payout_yield,                 // (#410) net payout ÷ market cap, sign kept
        "rnd_growth" => f.rnd_growth,                     // (#532) 3y ΔR&D ÷ old revenue: measured, unweighted
        "lynch_yield" => f.lynch_yield,                   // (#416) earnings_yield · EPS CAGR: measured, unweighted
        "sgr_yield" => f.sgr_yield,                       // (#416) earnings_yield · ROE · retention: measured, unweighted
        "exp_neg" => f.exp_neg,                           // (#416) earnings-yield CAGR (multiple contraction): measured, unweighted
        "op_rd" => f.op_rd,                               // (#417) Ball 2015 R&D-adjusted OP ÷ assets: measured, unweighted
        "discipline" => f.discipline,                     // (#417) EBITDA growth minus asset growth: measured, unweighted
        "fair_yield" => f.fair_yield,                     // (#523) FAIR ÷ price: measured, unweighted
        "oe_fair_yield" => f.oe_fair_yield,               // (#523) FAIR-OE ÷ price: measured, unweighted
        "fcf_cap_yield" => f.fcf_cap_yield,               // (#523) 3y-median FCF ÷ cap: measured, unweighted
        "low_turnover" => f.low_turnover,                 // (#531) −a year's share turnover: measured, unweighted
        "low_dro" => f.low_dro,                           // (#533) −receivables days, sector-demeaned: measured, unweighted
        "capex_light" => f.capex_light,                   // (#549) −capex ÷ OCF, annual, raw: measured, unweighted
        "share_iss_5y" => f.share_iss_5y,                 // (#1278) −5y share count CAGR: measured, unweighted
        "netdebt_assets" => f.netdebt_assets,             // (#1278) −net debt ÷ assets: measured, unweighted
        "eps_streak" => f.eps_streak,                     // (#1278) years of rising EPS, cap 8: measured, unweighted
        "underdep" => f.underdep,                         // (#1287) sector median minus own 3y D&A rate: measured, unweighted
        "cgo" => f.cgo,                                   // (#1287) capital-gains overhang, %: measured, unweighted
        "ocf_at_chg" => f.ocf_at_chg,                     // (#1290) 1y change in OCF over assets, points: measured, unweighted
        "capex_abn" => f.capex_abn,                       // (#1290) capex over revenue against its 3y mean, %: measured, unweighted
        "capx_pct" => f.capx_pct,                         // (#1353) same-date capx_gr3 percentile, high = LOW capex growth
        "fcf_pct" => f.fcf_pct,                           // (#1404) same-date fcf_yield percentile, high = FCF-rich
        "noa_pct" => f.noa_pct,                           // (#1413) same-date noa_gr1a percentile, high = SLOW NOA growth
        "nfna_pct" => f.nfna_pct,                         // (#1415) same-date nfna_gr1a percentile, high = FAST NFNA growth
        "dbnet_pct" => f.dbnet_pct,                       // (#1417) same-date dbnetis_at percentile, high = SLOW debt growth
        "ocf_pct" => f.ocf_pct,                           // (#1419) same-date ocf_at_chg percentile, high = OCF/assets rose
        "insider_own_pct" => f.insider_own_pct,           // (#1301) insiders' holding, % of shares: measured, unweighted
        "composite" => composite_factor(f),               // (Item 3) blend of the present factors
        _ => None,
    }
}

/// (#1359) Every name `select_fund_factor` routes, in arm order. `fund_factor_known_names_are_the_router_arms`
/// reads the match above and fails when an arm is added or dropped without this list.
pub(crate) const FUND_FACTOR_NAMES: &[&str] = &[
    "rev_cagr", "rev_accel", "gross_margin", "op_margin", "margin_trend", "eps_growth", "rev_yoy", "eps_yoy", "net_margin", "roe",
    "quality", "roic", "insider_net_buys_90d", "earnings_yield", "ebitda_yield", "peg_yield", "buyback_yield", "fcf_margin",
    "interest_cover", "net_cash_rev", "margin_stability", "accrual_gap", "asset_growth", "gp_assets", "cf_assets", "noa",
    "op_leverage", "mscore", "sbc", "goodwill", "org_cap", "int_yield", "rev_stability", "fcf_ev_yield", "sales_ev_yield",
    "value_composite", "book_yield", "small_pct", "ey_pct", "mom61_pct", "rnd_pct", "rnd_yield", "payout_yield", "rnd_growth",
    "lynch_yield", "sgr_yield", "exp_neg", "op_rd", "discipline", "fair_yield", "oe_fair_yield", "fcf_cap_yield", "low_turnover",
    "low_dro", "capex_light", "share_iss_5y", "netdebt_assets", "eps_streak", "underdep", "cgo", "ocf_at_chg", "capex_abn",
    "capx_pct", "fcf_pct", "noa_pct", "nfna_pct", "dbnet_pct", "ocf_pct", "insider_own_pct", "composite",
];

/// (#1359) Refuse a fund factor name the router does not know. `select_fund_factor` reads one as None, so a
/// typo in `growth_fund_factor` or a `growth_fund_extra` term used to fill every row with the same neutral and
/// move nothing, silently. `config::settings_of` calls this for every configured name, so the page, a local
/// overlay and `FOLIOMAN_CONFIG` all refuse it at load. Names built in code (the backtest's calibration row)
/// never pass through here.
pub(crate) fn fund_factor_known(name: &str) -> Result<(), String> {
    if FUND_FACTOR_NAMES.contains(&name) {
        Ok(())
    } else {
        Err(format!("fund factor {name:?} is not one of: {}", FUND_FACTOR_NAMES.join(", ")))
    }
}

/// (#1345) The live twin of the backtest's `ey_pct` stamp (`stamp_cohort_ranks` in commands/backtest.rs): each
/// name's percentile of `earnings_yield` among the names passed in, 0-100, high = cheap. Same formula: the count
/// of strictly lower yields over n−1, times 100, so ties share the lower rank and input order never matters.
/// Fewer than 2 yields rank nothing. A name with no yield reads None, and the term's neutral fills it.
pub fn stamp_ey_pct<'a>(funds: impl IntoIterator<Item = &'a mut FundFactors>) {
    let mut funds: Vec<&mut FundFactors> = funds.into_iter().collect();
    let mut col: Vec<f64> = funds.iter().filter_map(|f| f.earnings_yield).collect();
    col.sort_by(f64::total_cmp);
    let rank = |v: f64| col.partition_point(|x| x.total_cmp(&v).is_lt()) as f64 / (col.len() - 1) as f64 * 100.0;
    for f in funds.iter_mut() {
        f.ey_pct = if col.len() >= 2 { f.earnings_yield.map(rank) } else { None };
    }
}

/// (#1355) The live twin of the backtest's `capx_pct` stamp: [`stamp_ey_pct`]'s formula over `capx_gr3`, then
/// 100 minus it, as `stamp_cohort_ranks` writes it, so the slowest capex grower among the names passed in reads 100.
pub fn stamp_capx_pct<'a>(funds: impl IntoIterator<Item = &'a mut FundFactors>) {
    let mut funds: Vec<&mut FundFactors> = funds.into_iter().collect();
    let mut col: Vec<f64> = funds.iter().filter_map(|f| f.capx_gr3).collect();
    col.sort_by(f64::total_cmp);
    let rank = |v: f64| col.partition_point(|x| x.total_cmp(&v).is_lt()) as f64 / (col.len() - 1) as f64 * 100.0;
    for f in funds.iter_mut() {
        f.capx_pct = if col.len() >= 2 { f.capx_gr3.map(|v| 100.0 - rank(v)) } else { None };
    }
}

/// (#1406) The live twin of the backtest's `fcf_pct` stamp: [`stamp_ey_pct`]'s formula over `fcf_yield`, as
/// `stamp_cohort_ranks` writes it, so the most FCF-rich name among the names passed in reads 100.
pub fn stamp_fcf_pct<'a>(funds: impl IntoIterator<Item = &'a mut FundFactors>) {
    let mut funds: Vec<&mut FundFactors> = funds.into_iter().collect();
    let mut col: Vec<f64> = funds.iter().filter_map(|f| f.fcf_yield).collect();
    col.sort_by(f64::total_cmp);
    let rank = |v: f64| col.partition_point(|x| x.total_cmp(&v).is_lt()) as f64 / (col.len() - 1) as f64 * 100.0;
    for f in funds.iter_mut() {
        f.fcf_pct = if col.len() >= 2 { f.fcf_yield.map(rank) } else { None };
    }
}

/// (#344) The (#94) as-of splice trim's gate, lifted out of `backtest_quote` so it can be graded:
/// the knob ships OFF in both regimes, so inside that function its `&&` and its `!` were never read by
/// any test. Crypto is exempt either way — a coin's real 13x weeks are not redenomination joints.
fn pit_splice_trim(on: bool, ticker: &str) -> bool {
    on && !crate::picks::is_currency_quoted(ticker)
}

/// Build a Quote AS OF index `as_of` (inclusive) from the full history, filling ONLY the price-derived
/// fields the buy score reads — reusing the exact same horizon/SMA/vol/R²/drawdown fns on the `[..=as_of]`
/// slices, so the backtest scores a name exactly as the live tool would have on that day. note:
/// P/E and ROE are NOT reconstructed (no clean as-of source) and turnover is a uniform sentinel, so
/// those score terms go neutral here; dividends ARE, from the payouts dated on or before `as_of`
/// (see (D) below). The backtest validates the PRICE-based heuristic, which is the bulk of it.
///
/// (#88) `windows` is the SECOND half of the same train/serve skew `perf_nominal` closes. "so the
/// backtest scores a name exactly as the live tool would have on that day" — the sentence above — was
/// not true of the anchor: this used to hardcode an empty map here, so every leg fell back to
/// `default_anchor_half`, while the live path reads `anchor_windows` from settings and ci-settings
/// ships 1Y: 182 against that default's 90, 1M: 15 against 30 and 1W: 3 against 7. `return_1y` — the
/// input to `growth_min_1y_pct`, to `accel` (the heaviest term in the lane) and to `mom121` — was a
/// DIFFERENT ESTIMATOR in train and in serve. Pass an empty map for the old behaviour, which is what
/// the shipped lane still does until `backtest_anchor_windows` is turned on.
/// (#1391) The last `years` calendar years of a cutoff slice, by DATE — `closes[i..]` where `i` is the
/// first bar on or after `dates.last() - years`, so a quarterly, weekly or monthly series all answer
/// "ten years" with ten years. `years <= 0.0` is the whole slice (the knob's off state); a slice shorter
/// than the window is also the whole slice. `dates` and `closes` are parallel.
pub fn live_window<'a>(dates: &[NaiveDate], closes: &'a [f64], years: f64) -> &'a [f64] {
    if years <= 0.0 || closes.is_empty() || dates.len() != closes.len() {
        return closes;
    }
    let Some(last) = dates.last() else { return closes };
    let from = *last - Duration::days((years * 365.25).round() as i64);
    // `from` is never after the last date, so the last bar fails `*d < from` and `i < closes.len()`
    let i = dates.partition_point(|d| *d < from);
    &closes[i..]
}

/// (#1408) The 8-year twin of the range, R², drawdown and underwater stats, over `closes[i..]` from the first
/// bar on or after `dates.last()` minus 2920 days, `bars_yr` bars a year for the underwater years. None when no
/// bar predates that cutoff: the whole record IS its 8-year window. `fetch::quote_one` and `backtest_quote` both
/// build it here.
pub fn stats_8y(dates: &[NaiveDate], closes: &[f64], bars_yr: usize) -> Option<Stats8> {
    let i = dates.last().map(|last| dates.partition_point(|d| *d < *last - Duration::days(2920))).filter(|&i| i > 0)?;
    Some(Stats8 {
        range_pct: price_pct_rank(&closes[i..]),
        trend_r2: trend_r2(&closes[i..]),
        max_drawdown_pct: max_drawdown_pct(&closes[i..]),
        underwater_yrs: longest_underwater_yrs(&closes[i..], bars_yr),
    })
}

/// (#1408) [`stats_8y`] only while the (#1391) window knob is on (`years > 0.0`); None at 0.0, the off state
/// every golden was blessed on.
fn window_stats_8y(years: f64, dates: &[NaiveDate], closes: &[f64], bars_yr: usize) -> Option<Stats8> {
    if years > 0.0 { stats_8y(dates, closes, bars_yr) } else { None }
}

pub fn backtest_quote(
    ticker: &str,
    dates: &[NaiveDate],
    closes: &[f64],
    divs: &[(NaiveDate, f64)],
    as_of: usize,
    cadence: usize,
    windows: &BTreeMap<String, i64>,
) -> Quote {
    // (#1494) every measurement below reads `cadence`: the walk sets the process-wide one to it before calling,
    // the page's parity census cannot (one daily process, monthly bars, other names priced on other threads)
    let _cadence = MeasureScope::new(cadence);
    // (#94) THE AS-OF SPLICE TRIM. `parse_chart` used to drain the pre-splice head for the whole
    // record, which applies a redenomination retroactively: a 2015 glue joint deleted every pre-2015
    // bar for a 2005 cutoff, and `age_years` / `life_cagr` / MAXDD / trend R² were then measured on a
    // record this walk could not have seen. Trimming HERE, over `[..=as_of]` only, asks the question
    // the cutoff could actually answer. At the last bar it returns exactly what parse-time trimming
    // returned, so the live path is unchanged. 0 when the knob is off (the series arrived pre-trimmed,
    // so this finds nothing anyway) and for crypto, whose real 13x/wk weeks are not splices.
    let splice = if pit_splice_trim(crate::config::splice_trim_point_in_time(), ticker) {
        splice_trim_start(&dates[..=as_of], &closes[..=as_of], splice_rate_for(ticker, crate::config::splice_max_weekly_rate()))
    } else {
        0
    };
    // (#263) ...and the plateau twin, which needs no such gate: a flat run visible at this cutoff was
    // flat AT this cutoff, so trimming it asks a question the walk could actually answer. Composed by
    // `max` — a record can carry both lies, and the trustworthy start is after whichever ends later.
    let flat = flat_trim_start(&dates[..=as_of], &closes[..=as_of], crate::config::flat_run_max_years());
    let splice = splice.max(flat);
    let (d, c) = (&dates[splice..=as_of], &closes[splice..=as_of]);
    let mut quote = Quote::stub(ticker, "", "", ticker);
    // (D) as-of dividends. The module header used to say a walk-forward could not reconstruct these,
    // and the `dividend_weight` receipt called grading the term IMPOSSIBLE on that basis — both were
    // wrong. `Chart.divs` carries (ex-date, amount) for the whole history and the backtest fetch simply
    // dropped it; nothing had to be computed that `dividend_sums` doesn't already compute.
    //
    // LOOK-AHEAD SAFETY IS STRUCTURAL, not a filter written here: `dividends_in_window` anchors on
    // `dates.last()` and keeps only `ex_date <= last`, and `d` is the `[..=as_of]` slice — so a payout
    // after the cutoff cannot reach the score. Pass the full `dates` here and it silently would.
    //
    // Native currency on BOTH sides (`rate: Some(1.0)`, close as the price), and the yield is a ratio,
    // so the units cancel and no FX is needed. `price_eur` is read by exactly two things in picks.rs —
    // the dividend score term and the `div` display column — so filling it moves nothing else.
    // (#1477) `payout_guard` drops the payouts `payout_flags` flags on this cutoff's own slice first; the page
    // applies the same guard at its last bar, so train and serve read one payout list. Off, as walked.
    quote.div_eur = if crate::config::payout_guard() {
        dividend_sums(&guard_payouts(d, c, divs), d, Some(1.0))
    } else {
        dividend_sums(divs, d, Some(1.0))
    };
    quote.price_eur = c.last().copied();
    quote.perf = horizon_changes(d, c, None, windows, None); // calendar-based -> cadence-agnostic
    // (#1393) the endpoint ratio the momentum keys divide out, off the same slice `perf` was measured on
    quote.endpoint_ratio = endpoint_ratio(c);
    // (#1391) THE WINDOW. The live screen measures range, drawdown and R² on its ~10y daily chart
    // (`fetch::quote_one`) and `backtest::bench_range_pct` reads the index over a trailing 10 calendar
    // years, but these four were whole-life here — for a 2014 cutoff on GE, 1962-2014. Under
    // `backtest_live_window_years` they read the last N calendar years of the slice (by DATE, so the bar
    // size cannot change the span), and `stats_8y` is filled as `quote_one` fills it, so the 8y range gate
    // runs in the backtest for the first time. 0.0 = whole-life, byte-identical: `w` is the whole slice.
    let w = live_window(d, c, crate::config::backtest_live_window_years());
    quote.drawdown_pct = pct_from_high(w); // (#1391) windowed; whole-life ("all-time anchor") at 0.0
    quote.range_pct = price_pct_rank(w);
    // cadence = bars/year (252 daily, 12 monthly): vol over ~1y of bars; the long MA window scaled
    // from its daily session count so the SAME ~4y/200wk span is used on either cadence (cadence=252
    // reproduces the daily path exactly). note: monthly bars APPROXIMATE the daily vol/MA, not
    // equal them — fine, a backtest run is single-cadence so the cross-sectional ranks stay consistent.
    //
    // (#97) "cross-sectional ranks stay consistent" is true and is not the whole story: every knob that
    // reads this field is an ABSOLUTE threshold in per-bar % units (`sharpe_cap`, `sharpe_cap_etf`,
    // `growth_max_vol`, `growth_max_vol_crypto`, `normal_volatility_pct`), and a threshold does not care
    // that the ranks held. `daily_equivalent` puts both cadences in the same units; see its doc.
    let rescale = crate::config::vol_daily_equivalent();
    quote.volatility_pct = volatility_pct(c, cadence).map(|v| daily_equivalent(v, cadence, rescale));
    // (r39) same window/cadence as the vol above so `sortino` vs `sharpe_ref` differ ONLY in which
    // returns reach the denominator — the whole question the probe asks. Rescaled with it for the same
    // reason: leaving one of the pair in bar units would make the probe's ratio a cadence artefact.
    quote.downside_dev_pct =
        downside_deviation_pct(c, cadence).map(|v| daily_equivalent(v, cadence, rescale));
    // (P4) ONE month of the run's own bars, scaled from `cadence` exactly as the long MA below is scaled
    // from its session count, so a daily run reproduces the live 21-session window bar for bar.
    //
    // CEILING, and it is a real one: on a MONTHLY-cadence run this collapses to a single bar, and "the
    // largest single-bar move in the last month" becomes "that month's own return" — a different signal
    // wearing the same field name. The gate reading it is therefore only meaningful on the daily lane;
    // a monthly sweep of it is measuring something else and must not be pooled with a daily one.
    quote.max_daily_1m = max_daily_pct(c, (cadence / 12).max(1));
    // (#1136) a ratio of two stdevs on the same bars, so the bar length cancels and needs no rescale
    quote.vol_change = vol_change(c, cadence);
    let long_ma = crate::config::LONG_MA_SESSIONS * cadence / 252;
    quote.below_ma_pct = below_long_ma_pct(c, long_ma);
    // (#833) the young-name floor scales with the cadence exactly as the window does
    let brake_min = per_cadence(crate::config::growth_brake_min_sessions(), cadence);
    quote.above_ma_pct = above_long_ma_pct(c, stretch_window(c.len(), long_ma, brake_min));
    quote.trend_r2 = trend_r2(w); // (#1391) windowed; whole-life at 0.0
    // (#14) same fit, annualized by the run's cadence. (#1463) Over the window too: `fetch::quote_one` fits it on
    // the chart it fits the R² on, and this line read the whole slice, so the lifetime gate refused on a
    // fifty-year slope here and on a ten-year one on the page. Whole-life at 0.0.
    quote.trend_cagr = trend_cagr(w, cadence);
    // (#3j) whole-life endpoint CAGR over the SAME `[..=as_of]` slice, from the SAME `core::life_cagr`
    // the live fetch calls -> train==serve, exactly like `trend_cagr` above.
    //
    // This field used to be left `None` here, and `(#3i)` mistook that for a fact of nature — it
    // recorded the whole-life bar as "unmeasurable by construction, a point-in-time slice has no
    // whole-life history". WRONG: the slice starts at the FIRST bar of the full series, so the history
    // is right there and was simply never read. Filling it is what makes both the `(#3i)` gate and
    // `use_life_cagr` measurable at all — without it `long_cagr_from` falls back to the leg and the
    // knob reads INERT, reporting "no change" and looking like a safe flip.
    //
    // Read `core::life_cagr`'s caveat before trusting a number off this on the DAILY path: "life"
    // there is the ~10y fetch window. Horizon questions need `backtest ... 12` (MAX-monthly).
    quote.life_cagr = life_cagr(d, c);
    // (#182) LISTING AGE, off the SAME `[..=as_of]` slice, through the SAME `age_years` helper the
    // live fetch reads -> train==serve, exactly like `life_cagr` above. This is the `(#3i)`
    // mistake one field over: `(#33)`'s receipt recorded age as BACKTEST-BLIND ("age_years is None in
    // the backtest pool, so the gate never touches the validated edge; it only shapes the LIVE
    // screen") and treated that as a property of the walk. It is not — `d` starts at the first bar of
    // the (splice-trimmed) series, so the age is right there and was simply never read. Filling it is
    // what makes `growth_min_age_years` gradeable AT ALL; unfilled, the gate reads INERT and any arm
    // on it reports "no change" and looks like a safe flip. The `(#94)` splice trim above is what
    // keeps this honest: age is measured over the record THIS cutoff could have seen, not the whole
    // post-redenomination history. Still display-only in the shipped lane — the gate ships 0.0.
    quote.age_years = age_years(d);
    // (#3l) same slice, same free-accessor knob as the live fetch -> train==serve, like the two above.
    quote.capped_cagr = capped_life_cagr(d, c, crate::config::life_cagr_max_years());
    // (#99) the total-return twin, over the SAME `[..=as_of]` slice and the SAME dividends `div_eur`
    // already reads — so it is as-of by construction, not by a filter written here. Filling it is what
    // makes the dividend leg SIGHTED: the arithmetic was inline in `fetch.rs` and therefore live-only,
    // so `growth_min_cagr`'s price-only bar has never been A/B-able against a total-return one.
    // `d.last()` bounds the sum at the cutoff; a later payout cannot reach this number.
    let divs_to_date: f64 =
        d.last().map_or(0.0, |cut| divs.iter().filter(|(dt, _)| dt <= cut).map(|(_, v)| v).sum());
    quote.tr_cagr = tr_life_cagr(d, c, divs_to_date);
    quote.max_drawdown_pct = max_drawdown_pct(w); // (#1391) windowed; whole-life at 0.0
    // (#1391) the 8y twin, exactly as `fetch::quote_one` builds it (2920 days back, the run's cadence for
    // the underwater years); None when the knob is off, which is what every golden was blessed on, and
    // None when the slice is not longer than 8y — "its whole span IS the window", the field's own rule.
    quote.stats_8y = window_stats_8y(crate::config::backtest_live_window_years(), d, c, cadence);
    // closes-derived risk stats for the standalone PRICE-RISK probes (backtest report only — no
    // score path reads roll*/worst*). The hit-rate/worst windows scale with the run's cadence
    // (bars/year) so a MONTHLY run measures the same 5y/10y calendar span the daily run does — a
    // rolling multi-year window needs decades of history, which only the monthly series carries.
    quote.roll5y_pos_pct = rolling_positive_pct(c, 5, cadence);
    quote.worst_5y_pct = worst_rolling_pct(c, 5, cadence);
    quote.roll10y_pos_pct = rolling_positive_pct(c, 10, cadence);
    quote.worst_10y_pct = worst_rolling_pct(c, 10, cadence);
    // (#223) underwater_yrs is score-read (growth_underwater_weight) and was DAILY-ONLY because
    // `longest_underwater_yrs` hardcoded /252. `monthly = long || years >= 8` (backtest.rs), so every
    // graded horizon — 8y, 12y, 20y — and every fixture golden left this None and the term
    // contributed 0 to every name: a shipped, live-firing score term that was inert everywhere the
    // repo measures. `(#3k)` proved that empirically (zeroing the weight reproduced the 20y-stress
    // grid metric-for-metric) and could only record it. The divisor is now the run's own cadence, so
    // the stat is a calendar duration on either bar size; the monthly path leaves it None so the seven
    // goldens stay byte-identical (non-negotiable #1); the (#223) knob that could fill it was retired (#817).
    if cadence == 252 {
        quote.underwater_yrs = longest_underwater_yrs(c, cadence);
    }
    // (#1277) at every cadence, unlike the field above, so a census of these reads the graded runs
    quote.trend_r2_10y = last_decade(c, cadence).map(trend_r2);
    quote.underwater_yrs_10y = last_decade(c, cadence).and_then(|w| longest_underwater_yrs(w, cadence));
    // (#20) the LIVE growth lane excludes a name whose turnover is UNKNOWN (an untradeable/dead listing
    // like 0Y72.L). backtest_quote can't reconstruct turnover, but that absence is NOT a liquidity signal
    // here — mark it "liquid enough" so the exclusion stays a LIVE-ONLY gate (never fires in the backtest).
    // Uniform across every backtest name -> the additive liq_bonus is a constant offset -> cross-sectional
    // rank unchanged, validated edge untouched.
    quote.avg_turnover_eur = Some(1e15);
    quote
}

/// [1h, 6h, 12h] % changes = 1/6/12 hourly bars back. With ~hourly bars over several days this
/// fills for stocks too (was always n/a past a close when matched by wall-clock time).
pub fn intraday_changes(closes: &[f64]) -> [Option<f64>; 3] {
    [1, 6, 12].map(|b| intraday_pct(closes, b))
}

/// Average daily turnover (close × volume) over the last `n` sessions — a liquidity proxy.
/// Skips zero-turnover days (no volume reported); None if none usable. A thin name (tiny
/// turnover) is a riskier "opportunity" than a deep-liquid one, so picks can gate on it.
pub fn avg_turnover(closes: &[f64], volumes: &[f64], n: usize) -> Option<f64> {
    let len = closes.len().min(volumes.len());
    let start = len.saturating_sub(n);
    let vals: Vec<f64> = (start..len).map(|i| closes[i] * volumes[i]).filter(|x| *x > 0.0).collect();
    if vals.is_empty() {
        return None;
    }
    Some(vals.iter().sum::<f64>() / vals.len() as f64)
}

/// Average daily volume over the last `n` sessions, zero days skipped. For crypto the Yahoo
/// "volume" is ALREADY a notional currency amount (not a coin count), so this is turnover as-is
/// — no ×close (that would double-count). None if no usable day.
pub fn avg_volume(volumes: &[f64], n: usize) -> Option<f64> {
    let start = volumes.len().saturating_sub(n);
    let vals: Vec<f64> = volumes[start..].iter().copied().filter(|x| *x > 0.0).collect();
    if vals.is_empty() {
        return None;
    }
    Some(vals.iter().sum::<f64>() / vals.len() as f64)
}

/// Daily volatility: standard deviation of daily % returns over the last `n` sessions — the
/// asset's "normal swing". Lets the picks score judge whether a drawdown is unusually deep for
/// THIS asset (a real sale) or just its everyday noise. None if too few sessions. FX-agnostic.
pub fn volatility_pct(closes: &[f64], n: usize) -> Option<f64> {
    let len = closes.len();
    let start = len.saturating_sub(n + 1); // n returns need n+1 closes
    let rets: Vec<f64> = (start + 1..len)
        .map(|i| (closes[i] - closes[i - 1]) / closes[i - 1] * 100.0)
        .filter(|r| r.is_finite())
        .collect();
    if rets.len() < 2 {
        return None;
    }
    let mean = rets.iter().sum::<f64>() / rets.len() as f64;
    let var = rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / rets.len() as f64;
    Some(var.sqrt())
}

/// (#97) Per-bar dispersion, restated in DAILY-equivalent units.
///
/// A stdev of per-bar returns scales with the square root of the bar length, so the same asset prints
/// ~√21 ≈ 4.6× more volatility on the monthly bars a long backtest walks than on the daily bars the
/// live screen walks. `span_to_bars` already keeps every WINDOW the same calendar length across
/// cadences — this is the amplitude half of the same train==serve rule, and nothing did it before.
///
/// It matters because every consumer of `volatility_pct` is an ABSOLUTE threshold: `sharpe_cap` clamps
/// `long_cagr / vol`, so a 4.6× larger denominator makes the ratio 4.6× smaller and the cap stops
/// binding in the very run that fitted it, while live it binds for nearly every name that clears the
/// CAGR gate. Same for the `growth_max_vol*` ceilings and the `normal_volatility_pct` divisor. All
/// three horizons the ship rule cites (20y, 12y, 8y) are monthly — `long || years >= 8` — so this is
/// the scale every one of those receipts was measured at.
///
/// `off` returns `v` untouched. At cadence 252 the factor is exactly 1.0 and `v * 1.0` is exactly `v`,
/// so the LIVE path is bit-identical at either setting; only a non-daily run can move.
pub fn daily_equivalent(v: f64, cadence: usize, on: bool) -> f64 {
    if on { v * (cadence as f64 / 252.0).sqrt() } else { v }
}

/// (P4) MAX: the LARGEST single-bar % gain over the last `n` bars — the trailing-month extreme, not a
/// dispersion. Same walk, same `.is_finite()` filter and the same "returns need n+1 closes" arithmetic as
/// `volatility_pct` above, so the two never disagree about which bars are in the window.
///
/// One return IS a max (unlike a stdev, which needs two), so the guard is `is_empty`, not `len() < 2`.
/// Only GAINS are asked for: the crash day is already priced by `max_drawdown_pct` and by the downside
/// deviation, while the up-spike is the one this whole field exists for. A window with no up day at all
/// legitimately returns the least-negative return, which is the correct answer to "the biggest single-bar
/// move" and keeps the factor defined on a name that only fell.
pub fn max_daily_pct(closes: &[f64], n: usize) -> Option<f64> {
    let len = closes.len();
    let start = len.saturating_sub(n + 1); // n returns need n+1 closes — the same window as its twin
    (start + 1..len)
        .map(|i| (closes[i] - closes[i - 1]) / closes[i - 1] * 100.0)
        .filter(|r| r.is_finite())
        .max_by(|a, b| a.total_cmp(b))
}

/// (#1136) Volatility change: [`volatility_pct`] over the last `n` returns divided by the same over the `n`
/// before them, so a name whose swing doubled reads 2.0. None when the closes hold under two full windows
/// or the earlier window never moved (a zero divisor).
pub fn vol_change(closes: &[f64], n: usize) -> Option<f64> {
    let prior = closes.len().checked_sub(n).filter(|&k| k > n)?;
    let before = volatility_pct(&closes[..prior], n).filter(|&v| v > 0.0)?;
    Some(volatility_pct(closes, n)? / before)
}

/// (r39 probe) Downside twin of `volatility_pct` — same window, same per-bar % units, but only the
/// NEGATIVE returns contribute: RMS of `min(r, 0)` over ALL n periods (the standard target-0
/// downside deviation, so a name with few down bars isn't flattered by a thin denominator).
/// The whole point: Sharpe's denominator punishes a compounder for its UP-moves too, which is
/// exactly backwards for a lane that exists to surface high-CAGR winners. This is the denominator
/// that doesn't. Same `<2 returns -> None` guard as its twin; an all-positive stretch legitimately
/// returns 0.0, so a caller building a ratio MUST guard against dividing by it.
pub fn downside_deviation_pct(closes: &[f64], n: usize) -> Option<f64> {
    let len = closes.len();
    let start = len.saturating_sub(n + 1); // n returns need n+1 closes
    let rets: Vec<f64> = (start + 1..len)
        .map(|i| (closes[i] - closes[i - 1]) / closes[i - 1] * 100.0)
        .filter(|r| r.is_finite())
        .collect();
    if rets.len() < 2 {
        return None;
    }
    let sq = rets.iter().map(|r| r.min(0.0).powi(2)).sum::<f64>() / rets.len() as f64;
    Some(sq.sqrt())
}

/// Horizons over which `screen` totals dividends (label -> calendar days back).
pub const DIV_HORIZONS: &[(&str, i64)] =
    &[("1Y", 365), ("5Y", 1825), ("10Y", 3650), ("20Y", 7300)];

/// Sum of dividend amounts paid in `(last - days, last]`. `None` if the history doesn't
/// reach back `days` (window not fully covered → "n/a", like the perf horizons), so a
/// partial window never understates a payer. `divs` = (ex-date, amount/share).
pub fn dividends_in_window(divs: &[(NaiveDate, f64)], dates: &[NaiveDate], days: i64) -> Option<f64> {
    let last = *dates.last()?;
    let first = *dates.first()?;
    let start = last - Duration::days(days);
    if first > start {
        return None; // history too short to cover the whole window
    }
    Some(divs.iter().filter(|(d, _)| *d > start && *d <= last).map(|(_, a)| a).sum())
}

/// Total dividends/share in EUR for each DIV_HORIZON (native sum × `rate`). `None` per horizon =
/// history too short, or (#1145) FX unknown: a native GBp sum labelled EUR would read ~85x high
/// beside a pence-converted price, so no rate means no EUR sum, the same rule as `price_eur`.
pub fn dividend_sums(divs: &[(NaiveDate, f64)], dates: &[NaiveDate], rate: Option<f64>) -> Vec<Option<f64>> {
    DIV_HORIZONS
        .iter()
        .map(|(_, days)| Some(dividends_in_window(divs, dates, *days)? * rate?))
        .collect()
}

/// Average annual dividend yield (%) per DIV_HORIZON: total EUR paid in the window /
/// years in the window / current EUR price × 100. `None` per horizon = short history or
/// no/zero EUR price. `div_eur` must be the `dividend_sums` output (aligned to DIV_HORIZONS).
pub fn dividend_yields(div_eur: &[Option<f64>], price_eur: Option<f64>) -> Vec<Option<f64>> {
    let px = price_eur.filter(|p| *p > 0.0);
    DIV_HORIZONS
        .iter()
        .enumerate()
        .map(|(i, (_, days))| {
            let total = div_eur.get(i).copied().flatten()?;
            let years = *days as f64 / 365.0;
            Some(total / years / px? * 100.0)
        })
        .collect()
}

/// (#1477) Two checks on Yahoo's payout rows, from the classes yfinance's price-repair page lists (a duplicate
/// within 7 days; a payout 100x too big or too small). One code per payout, in order:
/// 0 clean; 1 (D1) a duplicate row: its ex-date 7 days or less after the payout before it, its amount within
/// 1 % of that one; 2 (D2) out of scale: above a quarter of the last close before its ex-date, or, once 5 or
/// more payouts that are neither D1 nor over that quarter carry a close before them, 50 to 150 times above or
/// below their median ratio (a £/pence or $/cents slip). A payout with no close before it gets no D2 check.
/// `dates`/`closes` are the history the payouts are read against, and only payouts up to its last bar should
/// be passed: the median then sees nothing a cutoff could not. Nothing here knows which payouts are real.
pub fn payout_flags(dates: &[NaiveDate], closes: &[f64], divs: &[(NaiveDate, f64)]) -> Vec<u8> {
    let mut flags = vec![0u8; divs.len()];
    for (j, w) in divs.windows(2).enumerate() {
        let ((d0, a0), (d1, a1)) = (w[0], w[1]);
        if (d1 - d0).num_days() <= 7 && (a1 - a0).abs() <= 0.01 * a0.abs().max(a1.abs()) {
            flags[j + 1] = 1;
        }
    }
    let ratio: Vec<Option<f64>> = divs
        .iter()
        .map(|(d, a)| {
            let i = dates.partition_point(|x| x < d).checked_sub(1)?;
            closes.get(i).copied().filter(|c| *c > 0.0).map(|c| a / c)
        })
        .collect();
    for (f, r) in flags.iter_mut().zip(&ratio) {
        if *f == 0 && r.is_some_and(|r| r > 0.25) {
            *f = 2;
        }
    }
    let mut pool: Vec<f64> = flags.iter().zip(&ratio).filter(|(f, _)| **f == 0).filter_map(|(_, r)| *r).collect();
    if pool.len() >= 5 {
        pool.sort_by(f64::total_cmp);
        let med = (pool[(pool.len() - 1) / 2] + pool[pool.len() / 2]) / 2.0;
        for (f, r) in flags.iter_mut().zip(&ratio) {
            let off = r.filter(|r| *r > 0.0 && med > 0.0).map(|r| (r / med).max(med / r));
            if *f == 0 && off.is_some_and(|o| (50.0..=150.0).contains(&o)) {
                *f = 2;
            }
        }
    }
    flags
}

/// (#1477) `divs` up to and including the last bar of `dates`, less what [`payout_flags`] flags when read
/// against that same history. Called with a cutoff's own slice, its flags see only the payouts and closes
/// the cutoff could see, so the guard adds no look-ahead to the walk.
pub fn guard_payouts(dates: &[NaiveDate], closes: &[f64], divs: &[(NaiveDate, f64)]) -> Vec<(NaiveDate, f64)> {
    let Some(&last) = dates.last() else {
        return Vec::new();
    };
    let seen: Vec<(NaiveDate, f64)> = divs.iter().copied().filter(|(d, _)| *d <= last).collect();
    let flags = payout_flags(dates, closes, &seen);
    seen.into_iter().zip(flags).filter(|(_, f)| *f == 0).map(|(p, _)| p).collect()
}

/// (#1477) The census's question for one cutoff: would the guard change its trailing-1Y payout sum, i.e. does
/// a payout [`payout_flags`] flags on this history have its ex-date in the last 365 days of `dates`?
pub fn payout_guard_moves_1y(dates: &[NaiveDate], closes: &[f64], divs: &[(NaiveDate, f64)]) -> bool {
    let Some(&last) = dates.last() else {
        return false;
    };
    let seen: Vec<(NaiveDate, f64)> = divs.iter().copied().filter(|(d, _)| *d <= last).collect();
    let start = last - Duration::days(365);
    seen.iter().zip(payout_flags(dates, closes, &seen)).any(|((d, _), f)| f != 0 && *d > start)
}

/// Signed % from a horizon entry; "n/a" if missing. ≥1000% drops the decimal so a +26522% 20Y cell
/// still fits the 8-char horizon column instead of overflowing it.
pub fn pct_cell(entry: Option<&(String, f64)>) -> String {
    match entry {
        Some((_, pct)) if pct.abs() >= 1000.0 => format!("{:+.0}%", pct),
        Some((_, pct)) => format!("{:+.1}%", pct),
        None => "n/a".to_string(),
    }
}

/// Largest single unit of a duration: s/m/h/d/w/M/Y (M=30d, Y=365d approx).
pub fn fmt_duration(td: Duration) -> String {
    let s = td.num_seconds();
    for (unit, sec) in [
        ("Y", 31_536_000i64), ("M", 2_592_000), ("w", 604_800),
        ("d", 86_400), ("h", 3_600), ("m", 60), ("s", 1),
    ] {
        if s >= sec {
            return format!("{}{}", s / sec, unit);
        }
    }
    "0s".to_string()
}

/// ('↑'/'↓'/'→', duration_str) for the current consecutive price run.
/// Span = first close of the run to the latest (calendar time).
pub fn trend_streak(dates: &[NaiveDate], closes: &[f64]) -> (&'static str, String) {
    let sign = |a: f64, b: f64| -> i32 { (a > b) as i32 - (a < b) as i32 };
    if closes.len() < 2 {
        return ("→", "0s".to_string());
    }
    let n = closes.len();
    let direction = sign(closes[n - 1], closes[n - 2]);
    if direction == 0 {
        return ("→", "0s".to_string());
    }
    let mut i = n - 1;
    while i >= 1 && sign(closes[i], closes[i - 1]) == direction {
        i -= 1;
    }
    let arrow = if direction > 0 { "↑" } else { "↓" };
    let span = *dates.last().expect("dates non-empty: lockstep with closes, len >= 2 guarded above") - dates[i];
    (arrow, fmt_duration(span))
}

/// (#329) xorshift64. The repo carries no random-number dependency, and the band has to read the same
/// at any thread count for the goldens to be stable, so three lines beat pulling in a crate.
pub(crate) fn next_rand(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// (Item 5) p-th percentile of an already-sorted slice (nearest-rank). NaN on empty.
/// (#107) `pub(crate)` so `picks::rank_robustness` reads its quartiles off THIS definition rather
/// than growing a second nearest-rank rule that rounds the other way on an even sample.
pub(crate) fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let idx = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (#1494) A scope holds its cadence for `measure_cadence`, a nested one shadows it, and each drop puts back
    /// the one it replaced, down to none (the process-wide cadence again).
    #[test]
    fn measure_scope_holds_its_cadence_and_puts_back_the_one_before() {
        let outer = MeasureScope::new(12);
        assert_eq!(measure_cadence(), 12);
        {
            let _inner = MeasureScope::new(252);
            assert_eq!(measure_cadence(), 252);
        }
        assert_eq!(measure_cadence(), 12);
        drop(outer);
        assert_eq!(MEASURE_CADENCE_HERE.get(), None);
    }

    /// (#1389) A deterministic 15 %/yr path with a random-walk noise of 3 %/month (an LCG, seed 13), 30 years
    /// of bars dated the 1st of the month — and the same path read on the 1st of each QUARTER, which is what
    /// Yahoo's `range=max` hands the long fetch for every pre-1985 listing.
    fn synthetic_monthly_and_quarterly() -> ((Vec<NaiveDate>, Vec<f64>), (Vec<NaiveDate>, Vec<f64>)) {
        let (mut x, g, sigma) = (13_u64, 1.15_f64.ln() / 12.0, 0.03);
        let (mut dates, mut closes, mut lc) = (Vec::new(), Vec::new(), 100.0_f64.ln());
        for m in 0..360_i32 {
            dates.push(NaiveDate::from_ymd_opt(1990 + m / 12, (m % 12 + 1) as u32, 1).unwrap());
            if m > 0 {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let z = (2.0 * (x as f64 / 18446744073709551616.0) - 1.0) * 3.0_f64.sqrt();
                lc += g + sigma * z;
            }
            closes.push(lc.exp());
        }
        let q: Vec<(NaiveDate, f64)> =
            dates.iter().zip(&closes).filter(|(d, _)| matches!(d.month(), 1 | 4 | 7 | 10)).map(|(d, c)| (*d, *c)).collect();
        ((dates, closes), (q.iter().map(|x| x.0).collect(), q.iter().map(|x| x.1).collect()))
    }

    /// (#1389) THE BAR-MIX DEFECT, PINNED. `backtest_quote` is handed `cadence` 12 for every series of a
    /// long run, but Yahoo answers `range=max` with QUARTERLY bars for a pre-1985 listing (and ^GSPC), so
    /// its constants mean the wrong thing there: the 47-bar long average is 11.75 years instead of 3.9, so
    /// the stretch above it triples and crosses the 150 hard gate on a path the monthly reading puts under
    /// 100; the 5-bar endpoint is 15 months instead of 5, so the 1Y leg reads a different return; a
    /// quarterly log slope annualised ×12 is ~3.4× the monthly `trend_cagr`. Same path, same code, same
    /// cadence argument — only the sampling differs. (#117) fixed the constants per series and lost; the
    /// explicit-span fetch (`urls.long_chart_explicit_span`) fixes the DATA. This test is what keeps the
    /// "a backtest run is single-cadence" assumption from returning unnoticed. (The unit suite pins
    /// `endpoint_smooth_days` to 1, so every endpoint here is the raw last close, not the walk's 5-bar mean.)
    #[test]
    fn a_quarterly_series_under_cadence_12_is_not_the_monthly_one() {
        let ((md, mc), (qd, qc)) = synthetic_monthly_and_quarterly();
        assert_eq!((mc.len(), qc.len()), (360, 120));
        let m = backtest_quote("X", &md, &mc, &[], mc.len() - 1, 12, &BTreeMap::new());
        let q = backtest_quote("X", &qd, &qc, &[], qc.len() - 1, 12, &BTreeMap::new());
        assert!(m.above_ma_pct < 100.0 && q.above_ma_pct > 150.0, "stretch monthly {:.1} vs quarterly {:.1}: the quarterly reading crosses growth_max_above_ma", m.above_ma_pct, q.above_ma_pct);
        assert!(q.above_ma_pct > 2.0 * m.above_ma_pct, "{:.1} vs {:.1}", m.above_ma_pct, q.above_ma_pct);
        let (tm, tq) = (m.trend_cagr.unwrap(), q.trend_cagr.unwrap());
        assert!(tq > 2.5 * tm && tm > 10.0 && tm < 20.0, "trend_cagr monthly {tm:.1} vs quarterly {tq:.1}: a quarterly slope ×12");
        let one_y = |x: &Quote| x.perf.iter().zip(HORIZONS).find(|(_, (l, _))| *l == "1Y").and_then(|(p, _)| p.as_ref().map(|p| p.1)).unwrap();
        assert!((one_y(&m) - one_y(&q)).abs() > 3.0, "1Y leg monthly {:.1} vs quarterly {:.1}: a 15-month endpoint is not a 5-month one", one_y(&m), one_y(&q));
        assert!(m.volatility_pct.is_some() && q.volatility_pct.is_some());
        // (#1393) both readings carry the endpoint ratio the momentum keys divide out. (#1397) It is exactly 1
        // here: under cfg!(test) `endpoint_smooth_days` is 1, so smoothed == raw. A riser's ratio under 1 is
        // pinned by `picks::tests::one_endpoint_removes_the_tilt_from_the_momentum_key`.
        assert_eq!((m.endpoint_ratio, q.endpoint_ratio), (Some(1.0), Some(1.0)));
    }

    /// (#1391) `live_window` is a span in CALENDAR years, so monthly and quarterly bars both answer "ten
    /// years" with ten years (the bar ON the boundary is in: 121 monthly, 41 quarterly); 0.0 and a short
    /// slice are the whole slice. On a 20-year path that runs 100 -> 1000 in its first five years, falls to
    /// 100 by year seven, sits there and steps to 200 in its last twenty months, the whole-life percentile
    /// fails the 80 range bar (most of its closes are the old peak) while the ten-year window clears it —
    /// the backtest's whole-life reading and the live screen's ten-year one decide the HARD gate
    /// differently (12.9 % of fixture cutoffs). The step is inside the endpoint smoothing either way, so
    /// the percentiles are the same at the unit suite's 1-bar endpoint and the backtest's 5-bar one.
    /// (#1397) The low stretch crawls up 0.001 a bar: an exactly flat one is a (#263) placeholder, and
    /// ci-settings' `flat_run_max_years: 2.0` cut it, which left `backtest_quote` the last 20 bars.
    /// With the knob off `backtest_quote` reads whole-life and leaves `stats_8y` None. (#1452) ci-settings
    /// ships 10.0 and the goldens are blessed on it; `config::backtest_live_window_years` answers 0.0 under
    /// `cfg!(test)`, so the off arm below reads the same in both CI regimes.
    #[test]
    fn live_window_is_calendar_years_and_moves_the_range_gate() {
        let ((md, mc), (qd, qc)) = synthetic_monthly_and_quarterly();
        assert_eq!(live_window(&md, &mc, 10.0).len(), 121, "ten years of monthly bars, boundary bar in");
        assert_eq!(live_window(&qd, &qc, 10.0).len(), 41, "ten years of quarterly bars, boundary bar in");
        assert_eq!(live_window(&md, &mc, 0.0).len(), 360, "0.0 is the whole slice");
        assert_eq!(live_window(&md[..24], &mc[..24], 10.0).len(), 24, "a short slice is the whole slice");
        let d: Vec<NaiveDate> = (0..240_i32).map(|m| NaiveDate::from_ymd_opt(2000 + m / 12, (m % 12 + 1) as u32, 1).unwrap()).collect();
        let c: Vec<f64> = (0..240).map(|m| match m {
            0..=60 => 100.0 + 15.0 * m as f64,         // 100 -> 1000 by year five
            61..=84 => 1000.0 - 37.5 * (m - 60) as f64, // -> 100 by year seven
            85..=219 => 100.0 + 0.001 * (m - 84) as f64, // never byte-equal, so `flat_trim_start` keeps it
            _ => 200.0,                                // the last twenty months
        }).collect();
        let win = live_window(&d, &c, 10.0);
        assert_eq!(win.len(), 121);
        let (whole, ten) = (price_pct_rank(&c), price_pct_rank(win));
        assert!(whole < 65.0 && ten > 80.0, "whole-life {whole:.1} refuses the 80 bar, the ten-year window {ten:.1} admits");
        let q = backtest_quote("X", &d, &c, &[], c.len() - 1, 12, &BTreeMap::new());
        assert!((q.range_pct - whole).abs() < 1e-9 && q.stats_8y.is_none(), "knob off: whole-life, no 8y stats");
        assert!(q.max_drawdown_pct > 89.0 && max_drawdown_pct(win) < 1e-9, "the 90 % fall is outside the window: {} vs {}", q.max_drawdown_pct, max_drawdown_pct(win));
        // (#1463) the trend's slope reads the window as well: this path falls 8.1 % a year whole-life, which the
        // lifetime gate refuses, and rises 5.9 % a year over its last ten years, which it admits
        let (life_t, ten_t) = (trend_cagr(&c, 12).unwrap(), trend_cagr(win, 12).unwrap());
        assert!((life_t + 8.11).abs() < 0.01 && (ten_t - 5.86).abs() < 0.01, "whole-life {life_t:.2}, ten years {ten_t:.2}");
        assert_eq!(q.trend_cagr, Some(life_t), "knob off: the whole-life slope");
        // (#1408) the cut is `*d < from`: a bar exactly `years` back is in, an older one is out
        let last = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap();
        let days = |n: i64| last - Duration::days(n);
        assert_eq!(live_window(&[days(2000), days(1461), last], &[1.0, 2.0, 3.0], 4.0).len(), 2, "1461 days = 4 years, in");
        assert_eq!(live_window(&[days(5000), last], &[1.0, 2.0, 3.0], 4.0).len(), 3, "dates and closes disagree: the whole slice");
        // (#1408) the 8y stats ride the knob: none at 0.0, the full twin when on
        let eight = stats_8y(&d, &c, 12).map(|s| s.max_drawdown_pct);
        assert!(eight.is_some() && window_stats_8y(0.0, &d, &c, 12).is_none());
        assert_eq!(window_stats_8y(10.0, &d, &c, 12).map(|s| s.max_drawdown_pct), eight);
    }

    /// (#1408) The endpoint ratio is the smoothed endpoint over the raw last close, None with no positive last close.
    #[test]
    fn endpoint_ratio_needs_a_positive_last_close() {
        assert_eq!(endpoint_ratio(&[]), None);
        assert_eq!(endpoint_ratio(&[1.0, 0.0]), None, "a zero last close has no ratio");
        assert_eq!(endpoint_ratio(&[3.0, 3.0]), Some(1.0), "flat closes: smoothed = raw at any span");
    }

    /// (#473) universe.json carries the buyer count on the flagged names alone, and the wasm engine
    /// reads it back unchanged.
    #[test]
    fn only_the_err_and_no_data_stubs_are_failed() {
        assert!(Quote::stub("X", "err", "", "X").is_failed() && Quote::stub("X", "no data", "", "X").is_failed());
        assert!(!Quote::stub("X", "€1", "", "X").is_failed());
    }

    #[test]
    fn super_buyers_rides_universe_json_only_when_set() {
        let plain = Quote::stub("A", "€1", "", "A");
        assert!(!serde_json::to_string(&plain).unwrap().contains("super_buyers"));
        let json = serde_json::to_string(&Quote { super_buyers: 9, ..plain }).unwrap();
        assert_eq!(serde_json::from_str::<Quote>(&json).unwrap().super_buyers, 9);
    }

    /// (#112) The two suffix tables answer different questions and must not be allowed to drift into
    /// each other. This pins the three ways `listing_currency` can be wrong in a way nobody would see
    /// on the printed line: a euro venue silently dropping out of the bloc, a bare symbol being read
    /// as anything other than a US listing, and — the one that matters — an UNRECOGNISED venue being
    /// guessed instead of refused. A guessed currency is a guessed FX exposure, which is the whole
    /// thing the footer that reads this exists to stop.
    #[test]
    fn an_unknown_venue_has_no_currency_rather_than_a_guessed_one() {
        // every euro venue shares EUR, and that is a fact about the euro, not a coincidence worth deriving
        for suf in ["DE", "F", "PA", "AS", "MI", "MC", "VI", "LS", "BR", "HE", "IR"] {
            assert_eq!(listing_currency(&format!("X.{suf}")), Some("EUR"), "{suf} is in the euro bloc");
        }
        assert_eq!(listing_currency("VOD.L"), Some("GBP"), "the pence quote is the same GBP exposure");
        assert_eq!(listing_currency("NESN.SW"), Some("CHF"));
        assert_eq!(listing_currency("ATCO-B.ST"), Some("SEK"), "EU membership is not euro membership");
        assert_eq!(listing_currency("NOVO-B.CO"), Some("DKK"), "same, the other Nordic half");
        assert_eq!(listing_currency("AAPL"), Some("USD"), "no suffix = a US line, as `market` also reads it");
        assert_eq!(listing_currency("BRK-B"), Some("USD"), "a share-class dash is not a venue");
        assert_eq!(listing_currency("X.ZZ"), None, "an unrecognised venue is unknown, never guessed");
        // every suffix `suffix_country` knows must carry a currency too — the drift this pins
        for suf in ["DE", "F", "L", "PA", "AS", "MI", "MC", "SW", "VI", "LS", "BR", "HE", "ST", "OL", "CO",
                    "IR", "TO", "HK", "T", "AX", "SA", "NS", "SS", "SZ", "KS"] {
            assert!(suffix_currency(suf).is_some(), "{suf} has a country but no currency");
            assert!(suffix_country(suf).is_some(), "{suf} has a currency but no country");
        }
    }

    /// (#263) the plateau twin: a placeholder repeated for years is trimmed, a real flat-ish stretch
    /// survives, and the NVD.DE shape it was built from produces the admission it was built to produce.
    #[test]
    fn flat_trim_start_cuts_placeholder_plateaus() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        // the real case, NVD.DE in miniature: one price repeated for ~6 years, then a traded tail.
        let dates = vec![
            ymd(2007, 12, 31), ymd(2011, 4, 30), ymd(2014, 1, 31), ymd(2017, 2, 28), ymd(2017, 3, 31),
            ymd(2026, 9, 7),
        ];
        let closes = vec![17.30, 13.075, 13.075, 13.075, 2.4175, 199.74];
        assert_eq!(flat_trim_start(&dates, &closes, 2.0), 4, "keep the first post-plateau close");
        // and the point of the round: the placeholder decade REFUSES a compounder the truth admits.
        let fiction = life_cagr(&dates, &closes).unwrap();
        let real = life_cagr(&dates[4..], &closes[4..]).unwrap();
        assert!(fiction < 19.0, "untrimmed fiction clears no 19.0 floor: {fiction}");
        assert!(real > 19.0, "post-plateau truth does: {real}");

        // a SHORT flat run is real data — the 2008-09 GFC window on Xetra sits at 8 monthly bars, and
        // trimming it would delete the crash from every record that lived through it.
        let gfc = vec![ymd(2008, 11, 30), ymd(2009, 3, 31), ymd(2009, 6, 30), ymd(2010, 6, 30)];
        assert_eq!(flat_trim_start(&gfc, &[5.3633, 5.3633, 5.3633, 7.0], 2.0), 0, "0.6y is not a plateau");

        // EXACT equality: a near-flat but genuinely traded stretch must survive untouched.
        let near = vec![ymd(2011, 1, 3), ymd(2014, 1, 3), ymd(2017, 1, 3), ymd(2020, 1, 3)];
        assert_eq!(flat_trim_start(&near, &[10.0, 10.000001, 10.0, 12.0], 2.0), 0);

        // a TRAILING plateau is never trimmed: there is no post-plateau bar, and "discard everything"
        // is not this function's answer. Also what keeps the index addressable at every call site.
        let tail = vec![ymd(2011, 1, 3), ymd(2020, 1, 3), ymd(2026, 1, 3)];
        assert_eq!(flat_trim_start(&tail, &[9.0, 5.0, 5.0], 2.0), 0);

        // off (0.0) is inert, and so is a plateau shorter than the bar it is measured against
        assert_eq!(flat_trim_start(&dates, &closes, 0.0), 0);
        assert_eq!(flat_trim_start(&dates, &closes, 20.0), 0);

        // two plateaus -> the LAST one wins, same precedence as the splice trimmer
        let two = vec![
            ymd(2005, 1, 3), ymd(2008, 1, 3), ymd(2009, 1, 3),
            ymd(2012, 1, 3), ymd(2015, 1, 3), ymd(2020, 1, 3),
        ];
        assert_eq!(flat_trim_start(&two, &[1.0, 1.0, 2.0, 3.0, 3.0, 4.0], 2.0), 5);

        assert_eq!(flat_trim_start(&[], &[], 2.0), 0, "empty in -> no trim");
    }

    #[test]
    fn clipped_head_trim_borrows_the_monthly_verdict() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        // LLY.DE in miniature: the 10y daily window opens inside the placeholder, the monthly series
        // (already trimmed) starts after it, so the clipped head goes.
        let dates = vec![ymd(2016, 10, 5), ymd(2017, 3, 1), ymd(2017, 11, 20), ymd(2017, 12, 1), ymd(2026, 10, 2)];
        let closes = vec![44.3, 44.3, 44.3, 71.2, 1026.8];
        assert_eq!(clipped_head_trim(&dates, &closes, ymd(2017, 12, 1)), 3);
        // a monthly series the trim never touched starts no later than the daily one -> untouched
        assert_eq!(clipped_head_trim(&dates, &closes, ymd(2016, 10, 1)), 0);
        assert_eq!(clipped_head_trim(&dates, &closes, ymd(2016, 10, 5)), 0, "same day is not later");
        // one bar is not a run
        assert_eq!(clipped_head_trim(&dates, &[44.3, 50.0, 60.0, 71.2, 1026.8], ymd(2017, 12, 1)), 0);
        // the head is the run and nothing after it, even when the run recurs later
        assert_eq!(clipped_head_trim(&dates, &[44.3, 44.3, 50.0, 44.3, 9.0], ymd(2017, 12, 1)), 2);
        // a wholly flat series keeps its bars, same trailing guard as `flat_trim_start`
        assert_eq!(clipped_head_trim(&dates, &[5.0; 5], ymd(2017, 12, 1)), 0);
        assert_eq!(clipped_head_trim(&[], &[], ymd(2017, 12, 1)), 0, "empty in -> no trim");
    }

    /// (splice) the trimmer must cut a redenomination joint, not real market history: the 0A08.L
    /// shape (×19.6 in 28 days) trims; the NVR shape (×26 across 92 days of real quarterly bars)
    /// survives — that pair is the assert that fails if anyone reverts to a raw step-ratio test.
    #[test]
    fn splice_trim_start_cuts_redenominations() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        // the real case: monthly bars, MXN head glued to a GBP tail at 2019-08-11 -> 2019-09-08
        let dates = vec![ymd(2019, 5, 5), ymd(2019, 8, 11), ymd(2019, 9, 8), ymd(2026, 7, 24)];
        let closes = vec![30.0, 30.53, 597.97, 650.0];
        assert_eq!(splice_trim_start(&dates, &closes, 2.0), 2, "keep the first post-splice close");
        // trimmed life CAGR is the fund's real single-digit number, not the +61%/yr fiction
        let fiction = life_cagr(&dates, &closes).unwrap();
        let real = life_cagr(&dates[2..], &closes[2..]).unwrap();
        assert!(fiction > 50.0, "untrimmed fiction: {fiction}");
        assert!(real < 10.0, "post-splice truth: {real}");
        // a wide REAL gap is not a splice: ×26 over 92 days = 1.28×/wk, under the 2.0 bar
        let gap_d = vec![ymd(2020, 1, 1), ymd(2020, 4, 2), ymd(2021, 1, 1)];
        assert_eq!(splice_trim_start(&gap_d, &[10.0, 260.0, 300.0], 2.0), 0, "raw-ratio regression");
        // sub-week clamp: one ordinary −10% DAY reads as 0.9/wk, not 0.9^7 = 0.48 tripping the floor
        let day_d = vec![ymd(2024, 6, 3), ymd(2024, 6, 4), ymd(2024, 6, 5)];
        assert_eq!(splice_trim_start(&day_d, &[100.0, 90.0, 91.0], 2.0), 0);
        // EXACTLY the bar is not past it, up or down: a one-week x2 and /2 both keep the whole series
        let wk = vec![ymd(2024, 6, 3), ymd(2024, 6, 10)];
        assert_eq!(splice_trim_start(&wk, &[10.0, 20.0], 2.0), 0);
        assert_eq!(splice_trim_start(&wk, &[20.0, 10.0], 2.0), 0);
        // the DOWN half: a ÷100 GBp->GBP step trims exactly like the ×19.6 one
        let dn_d = vec![ymd(2019, 1, 6), ymd(2019, 2, 3), ymd(2019, 3, 3), ymd(2026, 1, 4)];
        assert_eq!(splice_trim_start(&dn_d, &[500.0, 495.0, 4.95, 6.0], 2.0), 2);
        // off (0.0) is inert — every recorded receipt still holds
        assert_eq!(splice_trim_start(&dates, &closes, 0.0), 0);
        // two splices -> the LAST one wins
        let two_d = vec![ymd(2015, 1, 4), ymd(2015, 2, 1), ymd(2019, 8, 11), ymd(2019, 9, 8), ymd(2026, 7, 24)];
        assert_eq!(splice_trim_start(&two_d, &[1.0, 100.0, 102.0, 2000.0, 2100.0], 2.0), 3);
        // degenerate inputs: empty and single-point series trim nothing
        assert_eq!(splice_trim_start(&[], &[], 2.0), 0);
        assert_eq!(splice_trim_start(&dates[..1], &closes[..1], 2.0), 0);
    }

    /// (#497) a bare US symbol is judged with the trimmer off; a suffixed venue line keeps the bar
    #[test]
    fn splice_rate_for_exempts_bare_us_symbols() {
        assert_eq!(splice_rate_for("MRNA", 2.0), 0.0, "a real +129% week is not a splice");
        assert_eq!(splice_rate_for("0A08.L", 2.0), 2.0);
    }

    /// (#94) The as-of trim: a splice must not delete history that had not happened yet.
    ///
    /// Trimming at PARSE time keeps the last qualifying step in the WHOLE record, so a redenomination
    /// deletes the pre-splice head for every earlier cutoff too — the walk then scores a name whose
    /// `age_years`, `life_cagr`, MAXDD and trend R² are all measured on bars a 2005 observer would have
    /// had and a 2015 splice retroactively removed. The trimmer is pure and takes slices, so the fix is
    /// the slice: ask it what was knowable at `as_of` rather than what is known now. The last assertion
    /// is why the live path does not move — at the final bar the two questions have the same answer.
    #[test]
    fn a_splice_cannot_delete_history_that_had_not_happened_yet() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        // 10 monthly bars; a ×30 redenomination lands between index 5 and 6 (30^(7/30) = 2.21×/wk).
        let dates: Vec<NaiveDate> =
            (0..10).map(|i| ymd(2000, 1, 1) + chrono::Duration::days(i * 30)).collect();
        let closes: Vec<f64> = (0..10).map(|i| if i < 6 { 10.0 } else { 300.0 }).collect();

        // parse time, the whole record: the head goes, and every cutoff inherits that.
        assert_eq!(splice_trim_start(&dates, &closes, 2.0), 6);
        // as-of bar 4 the splice is still in the future — nothing is trimmed, because nothing happened.
        assert_eq!(splice_trim_start(&dates[..=4], &closes[..=4], 2.0), 0);
        assert_eq!(splice_trim_start(&dates[..=5], &closes[..=5], 2.0), 0, "the bar BEFORE the step");
        // as-of bar 6 it has happened, and the trim is the same one parse time applies.
        assert_eq!(splice_trim_start(&dates[..=6], &closes[..=6], 2.0), 6);
        // at the LAST bar the as-of question and the whole-record question coincide. That identity is
        // the whole reason moving the trim leaves the live path byte-identical.
        assert_eq!(
            splice_trim_start(&dates[..=9], &closes[..=9], 2.0),
            splice_trim_start(&dates, &closes, 2.0)
        );
    }

    /// (#99) tr_life_cagr: life_cagr's total-return twin. Same endpoints, dividends added to the ending
    /// price, so the two are None in exactly the same cases and their DIFFERENCE is the dividend
    /// contribution in CAGR points. Zero dividends must reproduce `life_cagr` exactly.
    #[test]
    fn tr_life_cagr_adds_the_payouts_the_price_series_dropped() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        // 10 years, price doubles: 2^(1/10) − 1 ≈ 7.18%/yr price-only.
        let dates = [ymd(2015, 1, 2), ymd(2025, 1, 2)];
        let closes = [100.0, 200.0];
        let price = life_cagr(&dates, &closes).unwrap();
        assert!((price - 7.177).abs() < 1e-3, "{price}");
        // no payouts -> the twin IS life_cagr, bit for bit. A non-payer must not move under the knob.
        assert_eq!(tr_life_cagr(&dates, &closes, 0.0), life_cagr(&dates, &closes));
        // 30 of dividends over the decade: (230/100)^(1/age) − 1 ≈ 8.68%/yr, a +1.5pt uplift the
        // price-only bar never sees — which is the whole of finding C2.
        let tr = tr_life_cagr(&dates, &closes, 30.0).unwrap();
        assert!((tr - 8.685).abs() < 1e-3, "{tr}");
        assert!(tr > price, "adding cash to the endpoint cannot lower the CAGR");
        // LOWER BOUND by construction: reinvesting those payouts would compound higher still.
        assert!(tr < (((200.0 + 30.0 * 1.5) / 100.0f64).powf(0.1) - 1.0) * 100.0);
        // the guards must match life_cagr's exactly, or the difference stops being like-for-like.
        assert_eq!(tr_life_cagr(&[ymd(2025, 1, 2)], &[100.0], 5.0), None); // under 6mo
        assert_eq!(tr_life_cagr(&dates, &[0.0, 200.0], 5.0), None); // non-positive first close
        assert_eq!(tr_life_cagr(&[], &[], 5.0), None);
    }

    #[test]
    fn age_years_is_days_over_365_25() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        // (#182) the gate `growth_min_age_years` reads this number and nothing else re-derives it,
        // so the DIVISOR is the whole contract. 731 days across a leap year is 2.0013y — pinned
        // tightly enough that `%` (-> 0.5) or `*` (-> 266_998) cannot survive.
        let two_years = vec![ymd(2020, 1, 1), ymd(2022, 1, 1)];
        assert!((age_years(&two_years).unwrap() - 2.0013).abs() < 1e-3, "{:?}", age_years(&two_years));
        // a single bar is 0.0, NOT None: per non-negotiable #5 a None PASSES the age gate, so the
        // youngest possible listing must answer 0.0 and be CUT, never wave through as missing data.
        assert_eq!(age_years(&[ymd(2026, 1, 5)]), Some(0.0));
        assert_eq!(age_years(&[]), None);
    }

    /// (#3l) capped_life_cagr: the window clamps to the LAST `max_years`, so a 40y series with a
    /// hot first decade reads LOWER capped than whole-life; a name younger than the cap keeps its
    /// whole life (min(age, cap)); 0.0 is off (None -> callers fall back to the rung, byte-inert);
    /// under 5y of history is None (pool guard — the rung ladder never ranked a name without a 5Y
    /// leg, and the window swap must not admit 6-month names); the cut lands at the first bar
    /// AT/AFTER `last − max_years`, never before it.
    #[test]
    fn capped_life_cagr_windows() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        // 40y series, ×100 in the first decade then flat: whole life ~12%/yr, last 30y ~0%/yr
        // (bar 1 sits at 1996-02-02, safely AFTER the 30y cut of 1996-01-06 — the cut date shifts
        // by leap days, so the fixture leaves a month of slack rather than betting on the calendar)
        let dates =
            vec![ymd(1986, 1, 5), ymd(1996, 2, 2), ymd(2006, 1, 5), ymd(2016, 1, 5), ymd(2026, 1, 5)];
        let closes = vec![1.0, 100.0, 100.0, 100.0, 100.0];
        let whole = life_cagr(&dates, &closes).unwrap();
        let capped = capped_life_cagr(&dates, &closes, 30.0).unwrap();
        assert!(whole > 10.0, "whole-life carries the hot decade: {whole}");
        assert!(capped.abs() < 0.1, "last 30y are flat: {capped}");
        // window boundary: first bar at/after the cut starts the window -> the 1996 bar, not 2006
        assert_eq!(capped, life_cagr(&dates[1..], &closes[1..]).unwrap());
        // cap longer than the record = whole life (min(age, cap))
        assert_eq!(capped_life_cagr(&dates, &closes, 60.0), life_cagr(&dates, &closes));
        // 0.0 = off -> None, callers keep the rung CAGR (byte-inert default)
        assert!(capped_life_cagr(&dates, &closes, 0.0).is_none());
        // pool guard: a 4y-old name is declined even though life_cagr itself would price it
        let young_d = vec![ymd(2022, 1, 5), ymd(2026, 1, 5)];
        let young_c = vec![10.0, 30.0];
        assert!(life_cagr(&young_d, &young_c).is_some());
        assert!(capped_life_cagr(&young_d, &young_c, 30.0).is_none());
        // degenerate: empty series
        assert!(capped_life_cagr(&[], &[], 30.0).is_none());
    }

    /// (consistency) rolling_positive_pct: an always-rising series scores 100%, always-falling
    /// 0%; exactly one window of history (or less) is None — no windows means NO CLAIM, never a
    /// fake 100%; a non-positive close at a window start skips that window instead of counting it.
    #[test]
    fn rolling_consistency_semantics() {
        const WIN: usize = 5 * 252;
        let rising: Vec<f64> = (1..=WIN + 50).map(|i| i as f64).collect();
        assert_eq!(rolling_positive_pct(&rising, 5, 252), Some(100.0));
        let falling: Vec<f64> = (1..=WIN + 50).rev().map(|i| i as f64).collect();
        assert_eq!(rolling_positive_pct(&falling, 5, 252), Some(0.0));
        assert!(rolling_positive_pct(&rising[..WIN], 5, 252).is_none()); // no full window -> no claim
        assert!(rolling_positive_pct(&[], 5, 252).is_none());
        // bad bar: zero close at the ONLY window's start -> that window skips -> nothing counted
        let mut bad = rising[..WIN + 1].to_vec();
        bad[0] = 0.0;
        assert!(rolling_positive_pct(&bad, 5, 252).is_none());
        // ...a zero at the window's END skips it too, and a flat window is not a positive one
        assert!(rolling_positive_pct(&[1.0, 0.0], 1, 1).is_none());
        assert_eq!(rolling_positive_pct(&[1.0, 1.0], 1, 1), Some(0.0));
        // (r16) decade fork: 6y of history HAS 5y windows but NO 10y window — the 10y stat must
        // say no-claim, never silently reuse the 5y answer (the win_years param must bite).
        let six_yrs: Vec<f64> = (1..=6 * 252).map(|i| i as f64).collect();
        assert!(rolling_positive_pct(&six_yrs, 5, 252).is_some());
        assert!(rolling_positive_pct(&six_yrs, 10, 252).is_none());
        // (r35) cadence: the SAME 5y window on MONTHLY bars needs only 5*12 points — so a 6-year
        // monthly series HAS a 5y window, where the daily bars_per_year (5*252) would find none.
        let monthly_6y: Vec<f64> = (1..=6 * 12).map(|i| i as f64).collect();
        assert!(rolling_positive_pct(&monthly_6y, 5, 12).is_some());
        assert!(rolling_positive_pct(&monthly_6y, 5, 252).is_none());
    }

    /// (underwater) longest_underwater_yrs: rising series never dips (0.0 — a legit value, not
    /// None); a falling series is underwater its whole length; a recovery resets the peak so only
    /// the longest run wins; data-hole closes are filtered before indexing; <2 usable -> None.
    #[test]
    fn underwater_semantics() {
        let rising: Vec<f64> = (1..=300).map(|i| i as f64).collect();
        assert_eq!(longest_underwater_yrs(&rising, 252), Some(0.0));
        let falling: Vec<f64> = (1..=5).rev().map(|i| i as f64).collect();
        assert_eq!(longest_underwater_yrs(&falling, 252), Some(4.0 / 252.0)); // 4 sessions since peak
        // dip (1) -> recovery at 101 resets the peak -> second, longer run (3) wins
        assert_eq!(longest_underwater_yrs(&[100.0, 90.0, 101.0, 95.0, 96.0, 97.0], 252), Some(3.0 / 252.0));
        // leading data hole filtered out, not treated as a 0.0 peak
        assert_eq!(longest_underwater_yrs(&[0.0, 100.0, 90.0, 101.0], 252), Some(1.0 / 252.0));
        assert_eq!(longest_underwater_yrs(&[100.0], 252), None);
        assert_eq!(longest_underwater_yrs(&[], 252), None);

        // (#223) the same walk on MONTHLY bars. Expected values are LITERAL, not `n / 12.0`: a
        // symbolic expectation recomputes itself alongside a mutated divisor and cannot kill it —
        // the gap that cost (#217) four missed mutants. Each series is chosen so the quotient is
        // exact in binary, so these are equalities and not epsilon compares.
        assert_eq!(longest_underwater_yrs(&rising, 12), Some(0.0), "0.0 is cadence-independent");
        let falling7: Vec<f64> = (1..=7).rev().map(|i| i as f64).collect();
        assert_eq!(longest_underwater_yrs(&falling7, 12), Some(0.5), "6 monthly bars = half a year");
        assert_eq!(longest_underwater_yrs(&[100.0, 90.0, 101.0, 95.0, 96.0, 97.0], 12), Some(0.25),
            "3 monthly bars = a quarter — the SAME series reads 3/252 daily, 21x shorter");
        // the arity guards answer identically on either cadence — they are about usable points
        assert_eq!(longest_underwater_yrs(&[100.0], 12), None);
        assert_eq!(longest_underwater_yrs(&[], 12), None);
        // and the divisor is really the argument: one series, two cadences, exact 21x ratio
        assert_eq!(
            longest_underwater_yrs(&falling7, 12).unwrap() / longest_underwater_yrs(&falling7, 252).unwrap(),
            21.0,
            "252/12 = 21: a DURATION converts by division, with no sqrt rescale"
        );
    }

    /// (#1277) last_decade: under five years of bars -> None; five to ten -> the whole record; over ten ->
    /// the last ten years only. `bars_per_year` 12 is a monthly run, 252 a daily one.
    #[test]
    fn last_decade_window() {
        let c: Vec<f64> = (1..=2520).map(|i| i as f64).collect();
        assert_eq!(last_decade(&c[..59], 12), None, "59 months is under five years");
        assert_eq!(last_decade(&c[..60], 12).map(<[f64]>::len), Some(60), "five years exactly: all of it");
        let w = last_decade(&c[..240], 12).unwrap();
        assert_eq!((w.len(), w[0]), (120, 121.0), "twenty years of months: the LAST 120 bars");
        assert_eq!(last_decade(&c[..1259], 252), None);
        assert_eq!(last_decade(&c, 252).map(<[f64]>::len), Some(2520));
    }

    /// (#1277) train = serve: a daily `backtest_quote` at the last bar reads `trend_r2_10y` and
    /// `underwater_yrs_10y` on the window the live fetch reads (`last_decade` of the whole chart at the
    /// ticker's bars per year): a 12y record cut to its last ten years, a 6y record whole, a 4y record None.
    #[test]
    fn window_stats_train_eq_serve() {
        for years in [12usize, 6, 4] {
            let n = years * 252;
            let start = NaiveDate::from_ymd_opt(2000, 1, 1).unwrap();
            let dates: Vec<NaiveDate> = (0..n).map(|d| start + chrono::Duration::days(d as i64)).collect();
            let closes: Vec<f64> =
                (0..n).map(|i| 100.0 * (1.0 + i as f64 / 500.0) * (1.0 + 0.2 * (i as f64 / 300.0).sin())).collect();
            let q = backtest_quote("X", &dates, &closes, &[], n - 1, 252, &BTreeMap::new());
            let bars = daily_bars_per_year("X");
            let live_r2 = last_decade(&closes, bars).map(trend_r2);
            let live_uw = last_decade(&closes, bars).and_then(|w| longest_underwater_yrs(w, bars));
            assert_eq!((q.trend_r2_10y, q.underwater_yrs_10y), (live_r2, live_uw), "{years}y");
            assert_eq!(live_r2.is_some(), years >= 5, "{years}y");
            assert!(live_uw.is_none_or(|u| u > 0.0), "the wiggle puts every record under water: {years}y");
        }
    }

    /// (worst-Ny) worst_rolling_pct: the MINIMUM window return wins (window A +10% vs window
    /// B −10% -> −10); a non-positive window endpoint skips that window, not the whole series;
    /// no full window -> None (no claim).
    #[test]
    fn worst_rolling_semantics() {
        const WIN: usize = 5 * 252;
        let mut closes = vec![1.0; WIN + 6];
        closes[0] = 100.0;
        closes[WIN] = 110.0; // window A (i=0): +10%
        closes[5] = 100.0;
        closes[5 + WIN] = 90.0; // window B (i=5): -10%
        assert!((worst_rolling_pct(&closes, 5, 252).unwrap() + 10.0).abs() < 1e-9);
        closes[0] = 0.0; // bad endpoint skips window A only
        assert!((worst_rolling_pct(&closes, 5, 252).unwrap() + 10.0).abs() < 1e-9);
        assert!(worst_rolling_pct(&vec![1.0; WIN], 5, 252).is_none()); // no full window -> no claim
        assert!(worst_rolling_pct(&[], 5, 252).is_none());
        // a zero close on EITHER end skips its window, never a -100% or an infinite one
        assert!(worst_rolling_pct(&[0.0, 2.0], 1, 1).is_none());
        assert!(worst_rolling_pct(&[1.0, 0.0], 1, 1).is_none());
        // (r16) decade fork: a 5y-window-deep series carries NO 10y claim
        assert!(worst_rolling_pct(&closes, 10, 252).is_none());
    }

    /// (#1009) Both walks start a window once a WEEK of bars: every 5th daily session, but every
    /// MONTHLY bar. One layout per cadence, three windows: window 0 flat, window 1 +100%, window 2
    /// -50%. The monthly walk sees all three; the daily walk starts only window 0, since bars 1 and 2
    /// are not weekly starts. Stepping 5 monthly bars, as before (#1009), read 0% and 0.0 here.
    #[test]
    fn rolling_walks_step_a_week_of_bars() {
        let three_windows = |bars_per_year: usize| {
            let win = 5 * bars_per_year;
            let mut c = vec![1.0; win + 3];
            c[win + 1] = 2.0; // window 1: 1 -> 2
            c[2] = 2.0;
            c[win + 2] = 1.0; // window 2: 2 -> 1
            c
        };
        let monthly = three_windows(12);
        assert_eq!(rolling_positive_pct(&monthly, 5, 12), Some(100.0 / 3.0));
        assert_eq!(worst_rolling_pct(&monthly, 5, 12), Some(-50.0));
        let daily = three_windows(252);
        assert_eq!(rolling_positive_pct(&daily, 5, 252), Some(0.0));
        assert_eq!(worst_rolling_pct(&daily, 5, 252), Some(0.0));
    }

    /// (r11) `calendar_year_returns`: complete-year pairs only — the current (partial) year and
    /// any year separated by a full-year data hole are skipped; zero closes never count as a
    /// year's last print; <2 usable years = empty (no claim).
    #[test]
    fn calendar_year_semantics() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        // 2022..2024 full years + a partial 2025: last closes 100, 110, 99, (partial 120)
        let dates = vec![
            ymd(2022, 3, 1), ymd(2022, 12, 30),
            ymd(2023, 6, 1), ymd(2023, 12, 29),
            ymd(2024, 12, 31),
            ymd(2025, 2, 3),
        ];
        let closes = vec![90.0, 100.0, 105.0, 110.0, 99.0, 120.0];
        let r = calendar_year_returns(&dates, &closes);
        assert_eq!(r.len(), 2); // 2023 and 2024; partial 2025 skipped
        assert_eq!(r[0].0, 2023);
        assert!((r[0].1 - 10.0).abs() < 1e-9); // 100 -> 110
        assert_eq!(r[1].0, 2024);
        assert!((r[1].1 + 10.0).abs() < 1e-9); // 110 -> 99
        // a zero 2024-year-end print must not become the year's last close
        let z = calendar_year_returns(&dates, &[90.0, 100.0, 105.0, 110.0, 0.0, 120.0]);
        assert_eq!(z.len(), 1); // only 2023 survives (2024 has no positive close at all)
        // year hole: 2022 then 2024 -> non-consecutive, no fake "annual" pair
        let hole = calendar_year_returns(
            &[ymd(2022, 12, 30), ymd(2024, 12, 31), ymd(2025, 2, 3)],
            &[100.0, 99.0, 120.0],
        );
        assert!(hole.is_empty());
        assert!(calendar_year_returns(&[ymd(2024, 1, 2)], &[100.0]).is_empty()); // <2 years
        assert!(calendar_year_returns(&[], &[]).is_empty());
    }

    /// (#17/Step 4) `endpoint_avg`: n=1 = the raw last close (the inert default must be byte-identical);
    /// n>1 averages the last n; n beyond the history clamps to the whole series. Pure math, no config.
    #[test]
    fn endpoint_avg_smooths_last_n() {
        let closes = [10.0, 20.0, 30.0, 40.0];
        assert_eq!(endpoint_avg(&closes, 1), 40.0); // default: raw last close
        assert_eq!(endpoint_avg(&closes, 2), 35.0); // mean of last 2
        assert_eq!(endpoint_avg(&closes, 0), 40.0); // 0 clamps up to 1
        assert_eq!(endpoint_avg(&closes, 99), 25.0); // clamps down to the full series
    }

    /// (#18) `span_to_bars`: a trading-days span means the same calendar time on any cadence —
    /// identity on daily bars, ÷21 on monthly bars, never 0.
    #[test]
    fn span_to_bars_converts_by_cadence() {
        assert_eq!(span_to_bars(105, 252), 105); // live daily: identity
        assert_eq!(span_to_bars(105, 12), 5); // 12y backtest monthly: ~5 months = 5 bars
        assert_eq!(span_to_bars(1, 252), 1); // inert default stays raw…
        assert_eq!(span_to_bars(1, 12), 1); // …on both cadences (min 1)
        // (#17) `measure_endpoint` feeds this the process-global `config::endpoint_smooth_days()`, so the
        // WIRING can't be asserted without mutating global config mid-run. Pin the shipped-inert default
        // instead: smoothing is edge-affecting (its own config receipt demands a 12y OOS re-validation
        // before changing), and switching it on silently is exactly what this catches.
        assert_eq!(crate::config::BuyHeuristic::default().endpoint_smooth_days, 1);
    }

    /// (#416) the two growth readings the backtest prices through `peg_yield`.
    #[test]
    fn sgr_and_ey_cagr_read_the_growth_term() {
        let near = |a: Option<f64>, b: f64| assert!((a.unwrap() - b).abs() < 1e-9, "{a:?} vs {b}");
        let f = |pay: f64, nm: f64| FundFactors {
            roe: Some(20.0),
            net_margin: Some(nm),
            revenue_ttm: Some(1000.0),
            payout_ttm: Some(pay),
            ..Default::default()
        };
        near(sgr_pct(&f(40.0, 10.0)), 12.0); // net income 100, retains 60% of a 20% ROE
        near(sgr_pct(&f(150.0, 10.0)), 0.0); // pays out more than it earns: retains nothing
        near(sgr_pct(&f(-50.0, 10.0)), 20.0); // net issuer: retains everything, never more
        assert_eq!(sgr_pct(&f(40.0, 0.0)), None); // no net income, no ratio
        assert_eq!(sgr_pct(&f(40.0, -5.0)), None);
        assert_eq!(sgr_pct(&FundFactors { payout_ttm: None, ..f(40.0, 10.0) }), None);
        near(ey_cagr(Some(21.0), Some(10.0)), 10.0); // 1.21 / 1.10 = 1.10: the multiple fell 10%/yr
        near(ey_cagr(Some(5.0), Some(5.0)), 0.0);
        assert_eq!(ey_cagr(None, Some(5.0)), None);
        assert_eq!(ey_cagr(Some(5.0), None), None);
    }

    /// (#417) `op_rd` adds R&D back by never subtracting it (XBRL SG&A excludes it), and `discipline`
    /// is two `grow` rates apart, so a non-positive EBITDA or asset base is None, never a ratio.
    #[test]
    fn op_rd_and_discipline_read_the_rows() {
        let r = |y: i32, assets: f64, ebitda: f64, sga: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(y, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y - 1, 12, 31).unwrap(),
            revenue: Some(1000.0),
            gross_margin: Some(50.0),
            sga_margin: sga,
            assets: Some(assets),
            ebitda: Some(ebitda),
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let f = fund_factors(&[r(2023, 1600.0, 200.0, Some(20.0)), r(2024, 2000.0, 300.0, Some(20.0))], cutoff, 5);
        assert_eq!(f.op_rd, Some(15.0)); // (50 − 20)% of 1000 over 2000
        assert_eq!(f.discipline, Some(25.0)); // EBITDA +50%, assets +25%
        let f = fund_factors(&[r(2023, 1000.0, 200.0, None), r(2024, 2000.0, 300.0, None)], cutoff, 5);
        assert_eq!(f.discipline, Some(-50.0)); // assets doubled on +50% EBITDA: undisciplined
        assert_eq!(f.op_rd, None); // no SG&A, no ratio
        assert_eq!(fund_factors(&[r(2023, 1600.0, -5.0, None), r(2024, 2000.0, 300.0, None)], cutoff, 5).discipline, None);
        assert_eq!(fund_factors(&[r(2024, 0.0, 300.0, Some(20.0))], cutoff, 5).op_rd, None);
    }

    /// (#728) Every flag needs its bound strictly crossed, and a missing field reads clean.
    #[test]
    fn red_flags_bite_strictly_past_each_bound() {
        let r = |nm, ocf, ic| FundRow { net_margin: Some(nm), ocf_margin: Some(ocf), interest_cover: Some(ic), ..Default::default() };
        assert_eq!(red_flags(&r(0.0, 0.0, 1.5), Some(&r(-1.0, 0.0, 9.0)), Some(-10.0), Some(-10.0)), [false; 6], "each bound itself reads clean");
        assert_eq!(red_flags(&r(-0.1, -0.1, 1.4), Some(&r(-0.1, 0.0, 9.0)), Some(-10.1), Some(-10.1)), [true; 6]);
        assert_eq!(red_flags(&r(-0.1, 0.0, 9.0), Some(&r(0.0, 0.0, 9.0)), Some(0.0), Some(0.0)), [true, false, false, false, false, false], "a first loss");
        assert!(!red_flags(&r(-0.1, 0.0, 9.0), None, Some(0.0), Some(0.0))[1], "no prior year");
        assert_eq!(red_flags(&FundRow::default(), None, None, None), [false; 6]);
        // (#1064) the share and revenue bounds as `yoy_pct` computes them: 100 -> 110 shares is exactly 10%, not over
        let d = |now, prior| yoy_pct(Some(now), Some(prior)).map(|v| -v);
        let (clean, rev) = (r(0.0, 0.0, 1.5), yoy_pct(Some(90.0), Some(100.0)));
        let exact = red_flags(&clean, None, rev, d(110.0, 100.0));
        assert_eq!(exact, [false; 6], "an exact 10% move reads clean");
        let over = red_flags(&clean, None, None, d(110.1, 100.0))[5];
        let edge = red_flags(&clean, None, None, Some(-10.0 - 1e-9))[5];
        assert!(over, "10.1% more shares is over the bound");
        assert!(!edge, "the slack edge itself reads clean");
    }

    /// (#1359) The load-time name list is the router's arms, read from this file's source, so adding a factor
    /// arm without listing it (or listing a name with no arm) fails here, not on a user's upload.
    #[test]
    fn fund_factor_known_names_are_the_router_arms() {
        let src = include_str!("core.rs");
        let body = src.split("pub fn select_fund_factor(").nth(1).and_then(|b| b.split("\n}\n").next()).unwrap();
        let mut arms: Vec<&str> =
            body.lines().filter_map(|l| l.trim_start().strip_prefix('"')?.split_once("\" =>").map(|(n, _)| n)).collect();
        let mut listed = FUND_FACTOR_NAMES.to_vec();
        arms.sort_unstable();
        listed.sort_unstable();
        assert_eq!(arms.len(), 70, "{arms:?}");
        assert_eq!(arms, listed);
        assert!(fund_factor_known("roic").is_ok());
        assert!(fund_factor_known("composite").is_ok());
        assert!(fund_factor_known("roic_typo").is_err_and(|e| e.contains("fund factor \"roic_typo\" is not one of: rev_cagr, rev_accel, ")));
    }

    /// `select_fund_factor`: each config name maps to its FundFactors field; an unknown name -> None
    /// (neutral) so a typo'd config can never panic the score. Pure, no network.
    #[test]
    fn select_fund_factor_maps_names() {
        let f = FundFactors {
            rev_cagr: Some(1.0),
            rev_accel: Some(2.0),
            fcf_cagr: None, // (#484) display only, no factor name selects it
            rev_cagr_short: None,
            fcf_cagr_short: None,
            rev_dash: false,
            fcf_dash: false,
            gross_margin: Some(3.0),
            op_margin: Some(4.0),
            margin_trend: Some(5.0),
            eps_growth: Some(6.0),
            rev_yoy: Some(19.0),
            eps_yoy: Some(20.0),
            net_margin: Some(21.0),
            roe: Some(11.0),
            quality: Some(18.0),
            roic: Some(22.0),
            financial: false,
            cash_ttm: None,
            red_flags: None,
            insider_net_buys_90d: Some(7.0),
            eps_ttm: Some(8.0),
            core_factor: None,
            earnings_yield: Some(9.0),
            ebitda_ttm: Some(50.0),
            shares_ttm: Some(2.0),
            net_debt: Some(-10.0),
            debt: Some(0.0),
            ebitda_yield: Some(16.0),
            peg_yield: Some(17.0),
            buyback_yield: Some(10.0),
            fcf_margin: Some(12.0),
            interest_cover: Some(13.0),
            net_cash_rev: Some(14.0),
            margin_stability: Some(15.0),
            accrual_gap: Some(23.0),
            asset_growth: Some(24.0),
            gp_assets: Some(25.0),
            cf_assets: Some(26.0),
            noa: Some(35.0),
            op_leverage: Some(36.0),
            mscore: Some(37.0),
            sbc: Some(38.0),
            goodwill: Some(39.0),
            org_cap: Some(40.0),
            int_book_ttm: Some(81.0),
            int_yield: Some(41.0),
            rev_stability: Some(27.0),
            fcf_ttm: Some(60.0),
            revenue_ttm: Some(70.0),
            fcf_ev_yield: Some(28.0),
            sales_ev_yield: Some(29.0),
            value_composite: Some(30.0),
            book_ttm: Some(80.0),
            book_yield: Some(31.0),
            mcap: Some(90.0),
            small_pct: Some(32.0),
            ey_pct: Some(77.0),
            mom61_pct: Some(78.0),
            rnd_pct: Some(79.0),
            rnd_ttm: Some(100.0),
            payout_ttm: Some(110.0),
            rnd_yield: Some(33.0),
            payout_yield: Some(34.0),
            rnd_growth: Some(51.0),
            lynch_yield: Some(42.0),
            sgr_yield: Some(43.0),
            fair_yield: Some(47.0),
            oe_fair_yield: Some(48.0),
            fcf_cap_yield: Some(49.0),
            low_turnover: Some(50.0),
            low_dro: Some(52.0),
            capex_light: Some(53.0),
            share_iss_5y: Some(54.0),
            netdebt_assets: Some(55.0),
            eps_streak: Some(56.0),
            underdep: Some(57.0),
            cgo: Some(58.0),
            ocf_at_chg: Some(59.0),
            capex_abn: Some(60.0),
            capx_gr3: Some(82.0),
            capx_pct: Some(83.0),
            fcf_yield: Some(84.0),
            fcf_pct: Some(85.0),
            noa_gr1a: Some(88.0),
            noa_pct: Some(89.0),
            nfna_gr1a: Some(86.0),
            nfna_pct: Some(87.0),
            dbnetis_at: Some(84.0),
            dbnet_pct: Some(83.0),
            ocf_pct: Some(81.0),
            insider_own_pct: Some(61.0),
            exp_neg: Some(44.0),
            op_rd: Some(45.0),
            discipline: Some(46.0),
            cap_fund: None,
            fcf_base: None,
            oe_base: None,
            ffo: FairLeg::default(),
            ni: FairLeg::default(),
            sti: None,
            eps_never_reported: false,
            filed: None,
            period_end: None,
            currency: None,
        };
        assert_eq!(select_fund_factor(&f, "rev_accel"), Some(2.0));
        assert_eq!(select_fund_factor(&f, "margin_trend"), Some(5.0));
        assert_eq!(select_fund_factor(&f, "eps_growth"), Some(6.0));
        assert_eq!(select_fund_factor(&f, "rev_cagr"), Some(1.0));
        assert_eq!(select_fund_factor(&f, "insider_net_buys_90d"), Some(7.0)); // (Item 4)
        assert_eq!(select_fund_factor(&f, "earnings_yield"), Some(9.0)); // (Item 19)
        assert_eq!(select_fund_factor(&f, "ebitda_yield"), Some(16.0)); // (EV/EBITDA)
        assert_eq!(select_fund_factor(&f, "peg_yield"), Some(17.0)); // (PEG probe)
        assert_eq!(select_fund_factor(&f, "buyback_yield"), Some(10.0));
        assert_eq!(select_fund_factor(&f, "roe"), Some(11.0)); // RAW ROE; NOT in composite (a level, and the blend already failed the lane)
        assert_eq!(select_fund_factor(&f, "quality"), Some(18.0)); // the ROE/ROA resolution — a DIFFERENT field, so the two names can't collapse into one
        assert_eq!(select_fund_factor(&f, "roic"), Some(22.0)); // (#43) the name `growth_fund_extra` selects on — a THIRD distinct field, not an alias of the two above
        assert_eq!(select_fund_factor(&f, "fcf_margin"), Some(12.0)); // (round 107) survival levels; NOT in composite either
        assert_eq!(select_fund_factor(&f, "interest_cover"), Some(13.0));
        assert_eq!(select_fund_factor(&f, "net_cash_rev"), Some(14.0));
        assert_eq!(select_fund_factor(&f, "margin_stability"), Some(15.0)); // (round 109)
        assert_eq!(select_fund_factor(&f, "accrual_gap"), Some(23.0)); // (P2) a FOURTH distinct field — not an alias of fcf_margin, which measures the level rather than the gap to earnings
        assert_eq!(select_fund_factor(&f, "asset_growth"), Some(24.0)); // (P3) the balance-sheet twin of rev_cagr, and NOT rev_cagr — a filer can grow assets while revenue stalls
        assert_eq!(select_fund_factor(&f, "gp_assets"), Some(25.0)); // (#405) NOT gross_margin: same numerator, the other denominator
        assert_eq!(select_fund_factor(&f, "cf_assets"), Some(26.0)); // (#407) NOT fcf_margin: same numerator, the asset denominator
        assert_eq!(select_fund_factor(&f, "rev_stability"), Some(27.0)); // (#407) NOT margin_stability: growth dispersion, not margin
        assert_eq!(select_fund_factor(&f, "fcf_ev_yield"), Some(28.0)); // (#408)
        assert_eq!(select_fund_factor(&f, "sales_ev_yield"), Some(29.0));
        assert_eq!(select_fund_factor(&f, "value_composite"), Some(30.0));
        assert_eq!(select_fund_factor(&f, "book_yield"), Some(31.0)); // (#409)
        assert_eq!(select_fund_factor(&f, "small_pct"), Some(32.0));
        assert_eq!(select_fund_factor(&f, "ey_pct"), Some(77.0)); // (#1341)
        assert_eq!(select_fund_factor(&f, "mom61_pct"), Some(78.0)); // (#1348)
        assert_eq!(select_fund_factor(&f, "rnd_pct"), Some(79.0)); // (#1351)
        assert_eq!(select_fund_factor(&f, "rnd_yield"), Some(33.0)); // (#410)
        assert_eq!(select_fund_factor(&f, "payout_yield"), Some(34.0));
        assert_eq!(select_fund_factor(&f, "noa"), Some(35.0)); // (#411) NOT asset_growth: the level of the balance sheet, not its growth
        assert_eq!(select_fund_factor(&f, "op_leverage"), Some(36.0));
        assert_eq!(select_fund_factor(&f, "mscore"), Some(37.0)); // (#412)
        assert_eq!(select_fund_factor(&f, "sbc"), Some(38.0));
        assert_eq!(select_fund_factor(&f, "goodwill"), Some(39.0));
        assert_eq!(select_fund_factor(&f, "org_cap"), Some(40.0)); // (#413)
        assert_eq!(select_fund_factor(&f, "int_yield"), Some(41.0));
        assert_eq!(select_fund_factor(&f, "lynch_yield"), Some(42.0)); // (#416)
        assert_eq!(select_fund_factor(&f, "sgr_yield"), Some(43.0));
        assert_eq!(select_fund_factor(&f, "exp_neg"), Some(44.0));
        assert_eq!(select_fund_factor(&f, "op_rd"), Some(45.0)); // (#417)
        assert_eq!(select_fund_factor(&f, "discipline"), Some(46.0));
        assert_eq!(select_fund_factor(&f, "fair_yield"), Some(47.0)); // (#523)
        assert_eq!(select_fund_factor(&f, "oe_fair_yield"), Some(48.0));
        assert_eq!(select_fund_factor(&f, "fcf_cap_yield"), Some(49.0));
        assert_eq!(select_fund_factor(&f, "low_turnover"), Some(50.0)); // (#531)
        assert_eq!(select_fund_factor(&f, "rnd_growth"), Some(51.0)); // (#532)
        assert_eq!(select_fund_factor(&f, "low_dro"), Some(52.0)); // (#533)
        assert_eq!(select_fund_factor(&f, "capex_light"), Some(53.0)); // (#549)
        assert_eq!(select_fund_factor(&f, "share_iss_5y"), Some(54.0)); // (#1278)
        assert_eq!(select_fund_factor(&f, "netdebt_assets"), Some(55.0)); // (#1278)
        assert_eq!(select_fund_factor(&f, "eps_streak"), Some(56.0)); // (#1278)
        assert_eq!(select_fund_factor(&f, "underdep"), Some(57.0)); // (#1287)
        assert_eq!(select_fund_factor(&f, "cgo"), Some(58.0)); // (#1287)
        assert_eq!(select_fund_factor(&f, "ocf_at_chg"), Some(59.0)); // (#1290)
        assert_eq!(select_fund_factor(&f, "capex_abn"), Some(60.0)); // (#1290)
        assert_eq!(select_fund_factor(&f, "capx_pct"), Some(83.0)); // (#1353)
        assert_eq!(select_fund_factor(&f, "fcf_pct"), Some(85.0)); // (#1404)
        assert_eq!(select_fund_factor(&f, "noa_pct"), Some(89.0)); // (#1413)
        assert_eq!(select_fund_factor(&f, "nfna_pct"), Some(87.0)); // (#1415)
        assert_eq!(select_fund_factor(&f, "dbnet_pct"), Some(83.0)); // (#1417)
        assert_eq!(select_fund_factor(&f, "ocf_pct"), Some(81.0)); // (#1419)
        assert_eq!(select_fund_factor(&f, "insider_own_pct"), Some(61.0)); // (#1301)
        assert_eq!(select_fund_factor(&f, "composite"), Some(3.5)); // (Item 3) mean(1..6) = 21/6, valuation excluded (buyback/valuation not blended)
        assert_eq!(select_fund_factor(&f, "nope"), None); // unknown -> neutral, never panics
        // (Item 19) earnings_yield helper: EPS/price in %, guarded against div-by-zero / missing EPS
        assert_eq!(earnings_yield(Some(5.0), 100.0), Some(5.0)); // 5/100 = 5%
        assert_eq!(earnings_yield(Some(-2.0), 50.0), Some(-4.0)); // loss-maker -> negative yield (floored later in score)
        assert_eq!(earnings_yield(Some(5.0), 0.0), None); // non-positive price -> None, no div-by-zero
        assert_eq!(earnings_yield(None, 100.0), None); // no EPS -> None

        // (#147) the inverse, the conversion that un-blinds the backtest's P/E. Round-trips
        // `earnings_yield` exactly, which is the property the fill in backtest.rs depends on.
        assert_eq!(pe_from_earnings_yield(Some(5.0)), Some(20.0)); // 5% yield <=> P/E 20
        assert_eq!(pe_from_earnings_yield(Some(2.5)), Some(40.0)); // and it is not a constant
        assert_eq!(pe_from_earnings_yield(Some(-4.0)), None); // loss-maker: NO negative multiple
        assert_eq!(pe_from_earnings_yield(Some(0.0)), None); // zero yield -> None, no div-by-zero
        assert_eq!(pe_from_earnings_yield(None), None); // nothing in -> nothing out
        // the round trip both directions, so neither side can drift to its own constant
        assert_eq!(pe_from_earnings_yield(earnings_yield(Some(5.0), 100.0)), Some(20.0));
        // (EV/EBITDA) ebitda_yield = EBITDA / (shares·price + net_debt), %, high = cheap
        assert_eq!(ev_ebitda_yield(Some(50.0), Some(2.0), Some(50.0), 25.0), Some(50.0)); // EV = 2*25 + 50 = 100 -> 50/100 = 50%
        assert_eq!(ev_ebitda_yield(Some(20.0), Some(2.0), Some(-10.0), 15.0), Some(100.0)); // net CASH: EV = 30 − 10 = 20 -> 20/20 = 100%
        assert_eq!(ev_ebitda_yield(Some(30.0), Some(3.0), None, 10.0), Some(100.0)); // no net_debt -> EV = mkt cap only (30) -> 30/30
        assert_eq!(ev_ebitda_yield(Some(-5.0), Some(2.0), Some(0.0), 10.0), None); // negative EBITDA -> None (multiple meaningless)
        assert_eq!(ev_ebitda_yield(Some(50.0), Some(2.0), Some(0.0), 0.0), None); // non-positive price -> None
        assert_eq!(ev_ebitda_yield(Some(50.0), None, Some(0.0), 10.0), None); // no shares -> no market cap -> None
        assert_eq!(ev_ebitda_yield(Some(10.0), Some(1.0), Some(-100.0), 10.0), None); // net cash swamps mkt cap -> EV<=0 -> None
        // every guard is STRICT: zero EBITDA, zero shares, a zero price, or an EV of exactly 0 is None
        assert_eq!(ev_ebitda_yield(Some(0.0), Some(1.0), None, 10.0), None);
        assert_eq!(ev_ebitda_yield(Some(5.0), Some(0.0), Some(10.0), 10.0), None);
        assert_eq!(ev_ebitda_yield(Some(5.0), Some(1.0), Some(10.0), 0.0), None);
        assert_eq!(ev_ebitda_yield(Some(5.0), Some(1.0), Some(-10.0), 10.0), None);
        // (PEG probe) peg_yield = earnings_yield(%) · CAGR(%-number) = 1/PEG · 100. peg_yield == 100 ⇔ PEG == 1; > 100 ⇔ PEG < 1 (cheap for growth)
        assert_eq!(peg_yield(Some(5.0), Some(20.0), 100.0), Some(100.0)); // ey 5% · g 20 = PEG (20/20)=1 marker
        assert_eq!(peg_yield(Some(5.0), Some(40.0), 100.0), Some(200.0)); // faster growth same price -> PEG 0.5 -> yield 200 (>100)
        assert_eq!(peg_yield(Some(-2.0), Some(20.0), 50.0), None); // loss-maker -> earnings_yield<0 filtered -> None (no fabricated "cheap")
        assert_eq!(peg_yield(Some(5.0), Some(-10.0), 100.0), None); // negative growth -> PEG sign-nonsense -> None
        assert_eq!(peg_yield(Some(5.0), Some(0.0), 100.0), None); // zero growth -> PEG infinite -> None
        assert_eq!(peg_yield(Some(5.0), None, 100.0), None); // no CAGR -> None
        assert_eq!(peg_yield(Some(5.0), Some(20.0), 0.0), None); // non-positive price -> earnings_yield None -> None
    }

    /// (#1345) Yields 9, 1, 5, 5 rank 100, 0, 33.3, 33.3 (ties share the lower rank, over n−1 = 3). A name with
    /// no yield reads None, even over a stale stamp. Two yields rank 0 and 100; one yield ranks nothing.
    #[test]
    fn stamp_ey_pct_ranks_earnings_yield_over_the_names_passed_in() {
        let ff = |ey: Option<f64>| FundFactors { earnings_yield: ey, ey_pct: Some(42.0), ..Default::default() };
        let pcts = |mut v: Vec<FundFactors>| {
            stamp_ey_pct(&mut v);
            v.iter().map(|f| f.ey_pct.map(|p| (p * 10.0).round() / 10.0)).collect::<Vec<_>>()
        };
        let four = [Some(100.0), Some(0.0), Some(33.3), None, Some(33.3)];
        assert_eq!(pcts(vec![ff(Some(9.0)), ff(Some(1.0)), ff(Some(5.0)), ff(None), ff(Some(5.0))]), four);
        assert_eq!(pcts(vec![ff(Some(4.0)), ff(Some(2.0))]), [Some(100.0), Some(0.0)]);
        assert_eq!(pcts(vec![ff(Some(7.0)), ff(None)]), [None, None]);
    }

    /// (#1355) Capex growth 50, -10, 20, 20 % reads 0, 100, 66.7, 66.7: ties share the lower percentile, 33.3, so
    /// both read 100 minus it. No capx_gr3 reads None over a stale stamp. Two growths read 100 and 0; one ranks nothing.
    #[test]
    fn stamp_capx_pct_ranks_capex_growth_low_first() {
        let ff = |g: Option<f64>| FundFactors { capx_gr3: g, capx_pct: Some(42.0), ..Default::default() };
        let pcts = |mut v: Vec<FundFactors>| {
            stamp_capx_pct(&mut v);
            v.iter().map(|f| f.capx_pct.map(|p| (p * 10.0).round() / 10.0)).collect::<Vec<_>>()
        };
        let four = [Some(0.0), Some(100.0), Some(66.7), None, Some(66.7)];
        assert_eq!(pcts(vec![ff(Some(50.0)), ff(Some(-10.0)), ff(Some(20.0)), ff(None), ff(Some(20.0))]), four);
        assert_eq!(pcts(vec![ff(Some(4.0)), ff(Some(2.0))]), [Some(0.0), Some(100.0)]);
        assert_eq!(pcts(vec![ff(Some(3.0)), ff(None)]), [None, None]);
    }

    /// (#1406) FCF yields 8, -3, 2, 2 % read 100, 0, 33.3, 33.3: ties share the lower percentile, and a cash burner
    /// keeps its sign, so it ranks last. No fcf_yield reads None over a stale stamp. Two yields read 100 and 0; one
    /// ranks nothing.
    #[test]
    fn stamp_fcf_pct_ranks_fcf_yield_high_first() {
        let ff = |y: Option<f64>| FundFactors { fcf_yield: y, fcf_pct: Some(42.0), ..Default::default() };
        let pcts = |mut v: Vec<FundFactors>| {
            stamp_fcf_pct(&mut v);
            v.iter().map(|f| f.fcf_pct.map(|p| (p * 10.0).round() / 10.0)).collect::<Vec<_>>()
        };
        let four = [Some(100.0), Some(0.0), Some(33.3), None, Some(33.3)];
        assert_eq!(pcts(vec![ff(Some(8.0)), ff(Some(-3.0)), ff(Some(2.0)), ff(None), ff(Some(2.0))]), four);
        assert_eq!(pcts(vec![ff(Some(4.0)), ff(Some(2.0))]), [Some(100.0), Some(0.0)]);
        assert_eq!(pcts(vec![ff(Some(3.0)), ff(None)]), [None, None]);
    }

    /// (FX) The three rules the price-joined factors rest on, pinned because each fails silently.
    ///
    /// 1. Same currency is the IDENTITY — bit-for-bit, before any rate is consulted. Every US filer
    ///    takes this path, so a regression here would move the validated edge without touching a factor.
    /// 2. Unknown currency ("") means LEAVE IT ALONE, not "convert". `"" != "USD"` is the trap: it would
    ///    push a plain US name through a USD→EUR rate and produce a ~1.16x wrong yield that reads fine.
    /// 3. `rate_as_of` looks BACKWARD only. Forward would be look-ahead in the walk-forward lane.
    #[test]
    fn fx_conversion_rules() {
        // 1 — identity, and note NO rates are supplied: the short-circuit must fire before it needs them
        assert_eq!(convert_price(100.0, "USD", "USD", None, None), Some(100.0));
        assert_eq!(convert_price(100.0, "usd", "USD", None, None), Some(100.0)); // case is not a currency difference
        // 2 — either side unknown -> untouched, never converted
        assert!(!needs_fx("", "USD"));
        assert!(!needs_fx("USD", ""));
        assert!(needs_fx("USD", "EUR"));
        assert_eq!(convert_price(100.0, "", "USD", Some(1.0), Some(0.86)), Some(100.0));
        // real conversion: EUR per USD 0.86, target EUR (rate 1.0) -> a $100 ADR is €86 in the filer's books
        assert_eq!(convert_price(100.0, "USD", "EUR", Some(0.86), Some(1.0)), Some(86.0));
        assert_eq!(convert_price(100.0, "USD", "EUR", None, Some(1.0)), None); // missing rate -> drop, don't guess
        assert_eq!(convert_price(100.0, "USD", "EUR", Some(0.86), Some(0.0)), None); // zero rate -> no div-by-zero
        // 3 — direction. Series has Jan and Mar; a Feb cutoff must see JAN's rate, never March's.
        let d = |m| NaiveDate::from_ymd_opt(2024, m, 1).unwrap();
        let series: BTreeMap<NaiveDate, f64> = [(d(1), 0.90), (d(3), 0.80)].into_iter().collect();
        assert_eq!(rate_as_of(&series, d(2)), Some(0.90), "look-ahead: a Feb cutoff cannot see March's rate");
        assert_eq!(rate_as_of(&series, d(3)), Some(0.80)); // exact hit is in-range (..=)
        assert_eq!(rate_as_of(&series, d(4)), Some(0.80)); // after the end -> last known, the honest carry-forward
        assert_eq!(rate_as_of(&series, d(1).pred_opt().unwrap()), None); // before the start -> no rate exists yet
        assert_eq!(rate_as_of(&BTreeMap::new(), d(2)), None); // no series -> caller drops the factor
    }

    /// (#82) `split_factor_since` is the whole of the split correction, so every branch is pinned here
    /// and the callers only have to decide WHEN to divide, never by what.
    ///
    /// The load-bearing case is #2. A journal line and a freshly fetched chart disagree about what one
    /// share is: Yahoo retro-adjusts `close`, the journal keeps the price as quoted on the day. Miss
    /// this factor and a 10:1 split reads as a permanent -90% in the live out-of-sample record.
    #[test]
    fn split_factor_compounds_only_what_came_after() {
        let d = |y, m| NaiveDate::from_ymd_opt(y, m, 1).unwrap();
        // 1 — the overwhelming case: no splits at all is the EMPTY PRODUCT, which is 1.0 and not 0.0.
        //     A factor of 0.0 would divide every price in the journal by zero.
        assert_eq!(split_factor_since(&[], d(2020, 1)), 1.0);
        let splits = [(d(2021, 1), 2.0), (d(2023, 1), 5.0)];
        // 2 — a price quoted before both is in a share definition 10x coarser than today's
        assert_eq!(split_factor_since(&splits, d(2020, 1)), 10.0, "2:1 then 5:1 compound, they do not add");
        assert_eq!(split_factor_since(&splits, d(2022, 1)), 5.0, "only the split that came after counts");
        assert_eq!(split_factor_since(&splits, d(2024, 1)), 1.0, "both already in the quoted price");
        // 3 — STRICTLY after. A split effective ON the snapshot date is already in that day's quote,
        //     so counting it would "correct" a price that needs no correcting — a 5x error, wrong way.
        assert_eq!(split_factor_since(&splits, d(2023, 1)), 1.0, "on-the-day is already priced in");
        assert_eq!(split_factor_since(&splits, d(2023, 1).pred_opt().unwrap()), 5.0, "one day earlier is not");
        // 4 — a non-positive ratio is dropped, never multiplied in: the field is only ever a divisor,
        //     so a 0.0 from a malformed payload would wipe the whole product out.
        assert_eq!(split_factor_since(&[(d(2021, 1), 0.0), (d(2021, 6), 3.0)], d(2020, 1)), 3.0);
        assert_eq!(split_factor_since(&[(d(2021, 1), -2.0)], d(2020, 1)), 1.0);
        // 5 — a reverse split is a ratio BELOW one, and it is carried, not filtered: 1:10 leaves one
        //     share where ten were, so the old price divides by 0.1 and gets ten times larger.
        assert_eq!(split_factor_since(&[(d(2021, 1), 0.1)], d(2020, 1)), 0.1);
    }

    /// (#1468) The hand list answers for its own tickers only, on the date of the first record line
    /// quoted on the new share: the line before it restates, that line does not.
    /// (#1492) Its stock lines are listed too, each dated at the split.
    #[test]
    fn hand_splits_lists_its_funds_and_nothing_else() {
        let day = |m, d| NaiveDate::from_ymd_opt(2026, m, d).unwrap();
        assert_eq!(hand_splits("LYBK.DE"), vec![(day(10, 28), 80.0)]);
        assert_eq!(hand_splits("SP5C.L"), vec![(day(10, 29), 100.0)]);
        assert_eq!(hand_splits("BNKE.PA"), hand_splits("LYBK.DE"), "the Paris line of the same share class");
        assert_eq!(hand_splits("SP5C.PA"), hand_splits("SP5C.L"));
        assert!(hand_splits("LYBK").is_empty() && hand_splits("AAPL").is_empty() && hand_splits("").is_empty());
        assert_eq!(split_factor_since(&hand_splits("LYBK.DE"), day(10, 27)), 80.0, "the last line on the old share");
        assert_eq!(split_factor_since(&hand_splits("LYBK.DE"), day(10, 28)), 1.0, "the first line on the new share");
        // (#1471) dated at the false first bar of the long history, years before the oldest record line
        assert_eq!(hand_splits("SRECHA.SW"), vec![(NaiveDate::from_ymd_opt(2010, 1, 1).unwrap(), 7.0)]);
        assert_eq!(split_factor_since(&hand_splits("SRECHA.SW"), day(1, 1)), 1.0, "no record line restates");
        // (#1492) a stock line, dated at the split
        assert_eq!(hand_splits("CP60.DE"), vec![(NaiveDate::from_ymd_opt(2024, 2, 20).unwrap(), 4.0)]);
    }

    /// (#424) `restate_for_splits` moves a filing onto the chart's basis, and only a filing that needs it.
    #[test]
    fn restate_for_splits_moves_only_pre_split_filings() {
        let d = |y, m| NaiveDate::from_ymd_opt(y, m, 1).unwrap();
        let row = |filed, ccy: Option<&str>| FundRow {
            filed,
            eps: Some(8.0),
            prior_eps: Some(4.0),
            shares: Some(100.0),
            prior_shares: Some(90.0),
            currency: ccy.map(String::from),
            ..Default::default()
        };
        // a 4:1 split, then a spin-off factor Yahoo books as a split
        let splits = [(d(2022, 6), 4.0), (d(2024, 6), 1.25)];
        let mut rows = vec![row(d(2022, 2), Some("USD")), row(d(2023, 2), Some("USD")), row(d(2024, 6), Some("USD")), row(d(2022, 2), None)];
        assert!(restate_for_splits(&mut rows, &splits));
        let got = |r: &FundRow| (r.eps, r.prior_eps, r.shares, r.prior_shares);
        // before both: ÷5 per share, ×5 shares
        assert_eq!(got(&rows[0]), (Some(1.6), Some(0.8), Some(500.0), Some(450.0)));
        // between: only the spin-off factor is still ahead of it
        assert_eq!(got(&rows[1]), (Some(6.4), Some(3.2), Some(125.0), Some(112.5)));
        // filed ON the split day: already on the new basis, untouched
        assert_eq!(got(&rows[2]), (Some(8.0), Some(4.0), Some(100.0), Some(90.0)));
        // FMP row (no currency): the legacy read, untouched
        assert_eq!(got(&rows[3]), (Some(8.0), Some(4.0), Some(100.0), Some(90.0)));
        // the same-filing ratios the growth reads divide by never move
        assert_eq!(rows[0].eps.unwrap() / rows[0].prior_eps.unwrap(), 2.0);
        assert_eq!(rows[0].shares.unwrap() / rows[0].prior_shares.unwrap(), 100.0 / 90.0);
        // no split after any filing: nothing moves, and it says so
        let mut late = vec![row(d(2025, 1), Some("USD"))];
        assert!(!restate_for_splits(&mut late, &splits));
        assert_eq!(late[0].eps, Some(8.0));
        // (#784) a strict twin shares its row's filing date, so it moves by the same factor
        let mut twin = [FundRow { strict: Some(Box::new(row(d(2022, 2), Some("USD")))), ..row(d(2022, 2), Some("USD")) }];
        assert!(restate_for_splits(&mut twin, &splits));
        assert_eq!(got(twin[0].strict.as_deref().unwrap()), got(&rows[0]));
        // (#785) a line first filed after both splits already states them: only the other side moves
        let mut own = [
            FundRow { eps_filed: Some(d(2025, 1)), ..row(d(2022, 2), Some("USD")) },
            FundRow { shares_filed: Some(d(2025, 1)), ..row(d(2022, 2), Some("USD")) },
        ];
        assert!(restate_for_splits(&mut own[..1], &splits));
        restate_for_splits(&mut own[1..], &splits);
        assert_eq!(got(&own[0]), (Some(8.0), Some(4.0), Some(500.0), Some(450.0)));
        assert_eq!(got(&own[1]), (Some(1.6), Some(0.8), Some(100.0), Some(90.0)));
        // the point of it: a pre-split EPS over the ADJUSTED close equals the raw as-of ratio. Raw close
        // 200 on 2022-03 is 40 on today's chart (÷4 ÷1.25), raw EPS 8 -> earnings yield 4% both ways.
        assert_eq!(earnings_yield(rows[0].eps, 200.0 / 5.0), earnings_yield(Some(8.0), 200.0));
    }

    /// (#425) `repair_share_scale` against each shape the cache census found, and the two it must not touch.
    /// Every row nets 2.5e9 of income on 1e10 of revenue, so NI ÷ EPS names the true count.
    #[test]
    fn repair_share_scale_fixes_the_broken_leg_and_only_that() {
        let row = |eps: Option<f64>, shares: f64, prior_eps: Option<f64>, prior_shares: Option<f64>| FundRow {
            revenue: Some(1e10),
            net_margin: Some(25.0),
            eps,
            shares: Some(shares),
            prior_eps,
            prior_shares,
            currency: Some("USD".into()),
            ..Default::default()
        };
        let got = |r: &FundRow| (r.eps, r.prior_eps, r.shares, r.prior_shares);
        let mut rows = vec![
            row(Some(10.0), 250.0, Some(9.0), Some(260.0)),             // 0 MCD: count tagged in millions
            row(Some(10.0), 250_000.0, None, Some(245_000.0)),          // 1 HSY: count tagged in thousands
            row(Some(10.0), 2.5e11, None, None),                        // 2 SHW: count three zeros HIGH
            row(Some(1e7), 2.5e8, Some(9e6), Some(2.4e8)),              // 3 HAL: the EPS is the broken leg
            row(Some(1e7), 2.5e8, Some(-3.0), None),                    // 4 HAL's first bad year: prior as filed
            row(Some(1250.0), 2e9, None, None),                         // 5 TX: EPS ×1000, count in band
            row(Some(0.125), 2e7, None, None),                          // 6 in band either way: count kept
            row(Some(0.05), 2.5e8, None, None),                         // 7 FNMA: NI ÷ EPS 200x, not clean
            row(Some(10.0), 2.5e8, Some(0.01), Some(4.23e5)),           // 8 AMT: the prior count alone
            row(None, 250.0, None, None),                               // 9 no EPS: nothing to judge by
            row(Some(0.0), 250.0, None, None),                          // 10 zero EPS
            row(Some(-10.0), 250.0, None, None),                        // 11 loss EPS on a profit: sign clash
        ];
        let untouched: Vec<_> = rows.iter().map(got).collect();
        assert_eq!(repair_share_scale(&mut rows), 8);
        assert_eq!(got(&rows[0]), (Some(10.0), Some(9.0), Some(2.5e8), Some(2.6e8)));
        assert_eq!(got(&rows[1]), (Some(10.0), None, Some(2.5e8), Some(2.45e8)));
        assert_eq!(got(&rows[2]), (Some(10.0), None, Some(2.5e8), None));
        assert_eq!(got(&rows[3]), (Some(10.0), Some(9.0), Some(2.5e8), Some(2.4e8)));
        assert_eq!(got(&rows[4]), (Some(10.0), Some(-3.0), Some(2.5e8), None));
        assert_eq!(got(&rows[5]), (Some(1.25), None, Some(2e9), None));
        // 2e7 and 2e10 are both real counts: the count stands as filed and the EPS answers for the gap
        assert_eq!(got(&rows[6]), (Some(125.0), None, Some(2e7), None));
        assert_eq!(got(&rows[7]), untouched[7]);
        // the prior EPS moves only with its own row's EPS: a real recovery off 0.01 is a clean 1000x too
        assert_eq!(got(&rows[8]), (Some(10.0), Some(0.01), Some(2.5e8), Some(4.23e8)));
        for i in 9..12 {
            assert_eq!(got(&rows[i]), untouched[i], "row {i}");
        }
        // idempotent: a repaired cache row read twice stays repaired
        assert_eq!(repair_share_scale(&mut rows), 0);
    }

    /// (#425) The ADS restate: per-share lines up by the ratio, counts down, and 1:1 is exact.
    /// (#786) The ratio is the one in force on the line's own filed date.
    #[test]
    fn restate_for_ads_moves_per_share_lines_onto_the_listing() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        let now = ymd(2026, 10, 1);
        assert_eq!((ads_ratio("PDD", now), ads_ratio("AAPL", now)), (4.0, 1.0));
        let adr = ["TM", "BABA", "BP", "TSM", "HSBC", "DEO", "HDB", "SHEL", "BHP", "GSK", "SNY"].map(|t| ads_ratio(t, now));
        assert_eq!(adr, [10.0, 8.0, 6.0, 5.0, 5.0, 4.0, 3.0, 2.0, 2.0, 2.0, 0.5], "(#459) 20-F cover ratios");
        // (#786) the 20-Fs either side of each change: BABA FY2018/FY2020, TM FY2021/FY2022, AZN's half share
        let dated = [
            ("BABA", ymd(2018, 7, 27)),
            ("BABA", ymd(2020, 7, 9)),
            ("TM", ymd(2021, 6, 24)),
            ("TM", ymd(2022, 6, 23)),
            ("AZN", ymd(2014, 3, 6)),
            ("AZN", ymd(2020, 2, 11)),
            ("AZN", ymd(2026, 3, 3)),
        ]
        .map(|(t, d)| ads_ratio(t, d));
        assert_eq!(dated, [1.0, 8.0, 2.0, 10.0, 1.0, 0.5, 1.0]);
        let row = FundRow {
            eps: Some(2.36),
            prior_eps: Some(2.6),
            shares: Some(5.9e9),
            prior_shares: Some(5.8e9),
            currency: Some("CNY".into()),
            filed: now,
            ..Default::default()
        };
        let got = |r: &FundRow| (r.eps, r.prior_eps, r.shares, r.prior_shares);
        let mut rows = vec![row.clone()];
        restate_for_ads(&mut rows, "PDD");
        assert_eq!(got(&rows[0]), (Some(9.44), Some(10.4), Some(1.475e9), Some(1.45e9)));
        let mut same = vec![row.clone()];
        restate_for_ads(&mut same, "AAPL");
        assert_eq!(got(&same[0]), got(&row));
        // a TM row filed before the split whose EPS line came after it: EPS x10, counts /2
        let late = FundRow { filed: ymd(2021, 6, 24), eps_filed: Some(ymd(2022, 6, 23)), ..row.clone() };
        let mut tm = vec![late.clone(), FundRow { eps_filed: None, shares_filed: late.eps_filed, ..late }];
        restate_for_ads(&mut tm, "TM");
        assert_eq!(got(&tm[0]), (Some(2.36 * 10.0), Some(26.0), Some(2.95e9), Some(2.9e9)));
        assert_eq!(got(&tm[1]), (Some(4.72), Some(5.2), Some(5.9e8), Some(5.8e8)));
    }

    /// (#491) quality on core earnings: Alphabet's marks come off ROE, a filer with no factor scores as
    /// filed, the 20x leverage test still falls back to ROA, and a profit on a pretax loss reads as a loss.
    #[test]
    fn core_quality_strips_marks_off_roe() {
        let row = |op: Option<f64>, pre: f64, ni: f64, roe: f64| FundRow {
            op_margin: op,
            pretax_margin: Some(pre),
            net_margin: Some(ni),
            roe: Some(roe),
            roa: Some(10.0),
            ..Default::default()
        };
        assert_eq!(core_quality(&row(Some(32.0), 38.0, 31.92, 30.0)), Some(30.0 * (32.0 / 38.0)));
        assert_eq!(core_quality(&row(None, 38.0, 31.92, 30.0)), Some(30.0), "a bank scores as filed");
        assert_eq!(core_quality(&row(Some(32.0), 38.0, 31.92, 300.0)), Some(10.0 * (32.0 / 38.0)));
        assert_eq!(core_quality(&row(Some(5.0), -2.0, 3.0, 30.0)), Some(30.0 * (-2.0 / 3.0)));
    }

    /// (#426) `core_factor` on each shape the formula answers, then `strip_noncore` over a series. Rows are
    /// margins (op, interest cover, pretax, net), so revenue never appears.
    #[test]
    fn core_factor_strips_gains_and_only_gains() {
        let row = |op: f64, cover: Option<f64>, pre: f64, ni: f64| FundRow {
            op_margin: Some(op),
            interest_cover: cover,
            pretax_margin: Some(pre),
            net_margin: Some(ni),
            ..Default::default()
        };
        // Alphabet-like: 32 of EBIT, no interest, 6 of marks on top of it
        assert_eq!(core_factor(&row(32.0, None, 38.0, 31.92)), Some(32.0 / 38.0));
        // pretax twice the clean EBIT − interest (20 at 4x cover = 5 interest) is exactly half
        assert_eq!(core_factor(&row(20.0, Some(4.0), 30.0, 22.5)), Some(0.5));
        assert_eq!(core_factor(&row(20.0, Some(4.0), 15.0, 11.25)), Some(1.0));
        // a mark LOSS under EBIT stays as filed: losses are never added back
        assert_eq!(core_factor(&row(20.0, None, 12.0, 9.0)), Some(1.0));
        // a tax-benefit release: net income over pretax, the excess comes off
        assert_eq!(core_factor(&row(10.0, None, 10.0, 15.0)), Some(10.0 / 15.0));
        // levered: 20 of EBIT at 2x cover pays 10 of interest before any gain is read
        assert_eq!(core_factor(&row(20.0, Some(2.0), 12.0, 9.0)), Some(10.0 / 12.0));
        // a profit on a pretax loss is all non-core, and reads as a loss
        assert_eq!(core_factor(&row(5.0, None, -2.0, 3.0)), Some(-2.0 / 3.0));
        // zero EBIT at zero cover: nothing core, never 0/0
        assert_eq!(core_factor(&row(0.0, Some(0.0), 5.0, 4.0)), Some(0.0));
        // a #420 filer's rebuilt EBIT an ulp under pretax is clean
        assert_eq!(core_factor(&row(10.0, None, 10.0 + 1e-12, 7.5)), Some(1.0));
        // nothing to judge: a loss year, a zero, a bank or insurer (no operating line), no pretax line
        assert_eq!(core_factor(&row(20.0, None, 15.0, -1.0)), None);
        assert_eq!(core_factor(&row(20.0, None, 15.0, 0.0)), None);
        assert_eq!(core_factor(&FundRow { op_margin: None, ..row(0.0, None, 15.0, 11.0) }), None);
        assert_eq!(core_factor(&FundRow { pretax_margin: None, ..row(20.0, None, 15.0, 11.0) }), None);

        let fy = |y: i32, r: FundRow| FundRow {
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            eps: Some(4.0),
            prior_eps: Some(2.0),
            ..r
        };
        let mut rows = vec![
            fy(2022, row(20.0, Some(4.0), 15.0, 11.25)), // clean, and the oldest: no prior row
            fy(2023, row(20.0, Some(4.0), 30.0, 22.5)),  // half of pretax is a gain
            fy(2024, row(20.0, None, 12.0, 9.0)),        // clean, but its prior year was half gains
            fy(2026, row(20.0, Some(4.0), 30.0, 22.5)),  // a skipped fiscal year: no prior row
        ];
        assert_eq!(strip_noncore(&mut rows), 2);
        let got: Vec<_> = rows.iter().map(|r| (r.eps, r.prior_eps)).collect();
        assert_eq!(got, [(Some(4.0), Some(2.0)), (Some(2.0), Some(2.0)), (Some(4.0), Some(1.0)), (Some(2.0), Some(2.0))]);
        // the count is rows that MOVED: a clean row alone is 0
        assert_eq!(strip_noncore(&mut [fy(2022, row(20.0, None, 12.0, 9.0))]), 0);
        // an FMP row carries no pretax line: untouched
        let mut fmp = vec![FundRow { eps: Some(4.0), prior_eps: Some(2.0), op_margin: Some(20.0), net_margin: Some(9.0), ..Default::default() }];
        assert_eq!(strip_noncore(&mut fmp), 0);
        assert_eq!((fmp[0].eps, fmp[0].prior_eps), (Some(4.0), Some(2.0)));
    }

    /// `quality_return`: ROE when equity is positive, ROA when it isn't. The sign test is indirect (the
    /// row carries no equity, only net margin, and NI÷equity flips sign exactly when equity < 0), which
    /// is why every branch is pinned — a wrong one shows up as a plausible number, not an error.
    #[test]
    fn quality_return_falls_back_on_negative_equity() {
        // normal filers: ROE kept verbatim, ROA ignored even when present
        assert_eq!(quality_return(Some(30.1), Some(8.0), Some(15.0)), Some(30.1));
        assert_eq!(quality_return(Some(-5.0), Some(-2.0), Some(-3.0)), Some(-5.0)); // genuine loss-maker: real negative ROE
        assert_eq!(quality_return(Some(-27.0), Some(4.0), None), Some(-27.0)); // no margin -> can't judge -> keep ROE
        // negative equity: profit ÷ negative equity (HCA -112.6 on a +9% margin) -> ROA instead
        assert_eq!(quality_return(Some(-112.6), Some(9.0), Some(9.0)), Some(9.0));
        // double negative: loss ÷ negative equity reads POSITIVE — the fake the sign test exists to catch
        assert_eq!(quality_return(Some(40.0), Some(-3.5), Some(-3.0)), Some(-3.5));
        // no ROE at all -> ROA carries the row rather than blanking it
        assert_eq!(quality_return(None, Some(7.0), Some(12.0)), Some(7.0));
        // neither -> None (NEUTRAL in the score), never a fabricated 0
        assert_eq!(quality_return(None, None, Some(12.0)), None);
        assert_eq!(quality_return(Some(-112.6), None, Some(9.0)), None); // meaningless ROE, no fallback -> drop it

        // (#42) COLLAPSED (but positive) equity — every sign test above passes these, which is the whole
        // reason the multiplier test exists. Real cached SEC rows, so the numbers are the live ones.
        assert_eq!(quality_return(Some(3948.1), Some(13.1), Some(11.0)), Some(13.1)); // CL, 302x
        assert_eq!(quality_return(Some(406.8), Some(10.9), Some(12.0)), Some(10.9)); // GDDY, 37x
        assert_eq!(quality_return(Some(41.0), Some(1.3), Some(2.0)), Some(1.3)); // BA, 31x — a MODEST ROE, caught on leverage
        // ...and the names a LEVEL rule would wrongly hit. AAPL's 4.9x is the same leverage as ITW's
        // 5.0x; both keep their ROE, which is the asymmetry the old |ROE|>100 cell could not see.
        assert_eq!(quality_return(Some(151.9), Some(31.2), Some(26.9)), Some(151.9)); // AAPL, 4.9x
        assert_eq!(quality_return(Some(95.0), Some(19.0), Some(14.0)), Some(95.0)); // ITW, 5.0x
        assert_eq!(quality_return(Some(156.2), Some(45.9), Some(30.0)), Some(156.2)); // APP, 3.4x
        // exactly AT the bar swaps (`>=`), a hair under keeps — the boundary, since 20x is a chosen line
        assert_eq!(quality_return(Some(200.0), Some(10.0), Some(10.0)), Some(10.0));
        assert_eq!(quality_return(Some(199.0), Some(10.0), Some(10.0)), Some(199.0));
        // no ROA -> multiplier unjudgeable -> the sign test decides alone, exactly as before (#42)
        assert_eq!(quality_return(Some(3948.1), None, Some(11.0)), Some(3948.1));
        // a NON-POSITIVE ROA can't form a multiplier (assets are positive, so roa <= 0 means a LOSS, and
        // the sign test already owns that case). Guard against a divide that would flip the comparison.
        assert_eq!(quality_return(Some(-50.0), Some(-2.0), Some(-4.0)), Some(-50.0));
    }

    /// (#43) `roic_return`: EBIT ÷ (equity + net debt), with equity RECONSTRUCTED as NI ÷ ROE — every
    /// number derived, none of them filed, so each branch is pinned against a hand-computed value. A
    /// wrong branch here prints a plausible percentage, never an error.
    #[test]
    fn roic_return_derives_and_falls_back() {
        let approx = |got: Option<f64>, want: f64| {
            assert!(got.is_some_and(|g| (g - want).abs() < 1e-9), "got {got:?}, want {want}");
        };
        // THE THESIS, arithmetically. rev 1000, op 12% -> EBIT 120; net 7% -> NI 70; ROE 35% -> equity
        // 200; +400 net debt -> invested capital 600 -> ROIC 20.0%. The same business reads 35% on ROE
        // and 20% on ROIC, and the 15-point gap IS the borrowed capital `quality` cannot see.
        approx(roic_return(Some(1000.0), Some(12.0), Some(7.0), Some(35.0), Some(5.0), Some(400.0)), 20.0);
        // …and with NO leverage the two must agree, or the reconstruction is wrong: equity 200, net debt
        // 0 -> IC 200 -> EBIT 120 / 200 = 60%, on the same 35% ROE. (EBIT > NI, so ROIC > ROE unlevered
        // — the tax-and-interest wedge, not an error.)
        approx(roic_return(Some(1000.0), Some(12.0), Some(7.0), Some(35.0), Some(5.0), Some(0.0)), 60.0);

        // NEGATIVE INVESTED CAPITAL (BKNG shape): bought back past zero equity. NI 250 ÷ ROE −50% ->
        // equity −500; +200 net debt -> IC −300 -> the EBIT/ASSETS branch. ROA 10% -> assets 2500 ->
        // 300/2500 = 12.0%. Note the ROE here is a FAKE (profit ÷ negative equity), which is exactly
        // the name this factor must not blank out.
        approx(roic_return(Some(1000.0), Some(30.0), Some(25.0), Some(-50.0), Some(10.0), Some(200.0)), 12.0);
        // net CASH deeper than equity reaches the same branch from the other side
        approx(roic_return(Some(1000.0), Some(30.0), Some(25.0), Some(50.0), Some(10.0), Some(-800.0)), 12.0);
        // invested capital of EXACTLY 0 takes the assets branch, never a division by zero: NI 1 / ROE 50%
        // -> equity 2, -2 net debt -> IC 0 -> ROA 25% -> assets 4 -> EBIT 1 / 4 = 25.0%
        approx(roic_return(Some(2.0), Some(50.0), Some(50.0), Some(50.0), Some(25.0), Some(-2.0)), 25.0);

        // BANK / INSURER / REIT: no operating margin filed -> no EBIT under ANY denominator -> None,
        // NOT a fabricated 0. 114 of the 509 cached filers land here and keep scoring on `quality`.
        assert_eq!(roic_return(Some(1000.0), None, Some(7.0), Some(35.0), Some(5.0), Some(400.0)), None);
        assert_eq!(roic_return(None, Some(12.0), Some(7.0), Some(35.0), Some(5.0), Some(400.0)), None);
        assert_eq!(roic_return(Some(1000.0), Some(12.0), None, Some(35.0), Some(5.0), Some(400.0)), None);

        // ROE 0 is a division by ZERO, not a zero return: invested capital becomes UNKNOWN, which takes
        // the same assets branch as dead capital rather than emitting an infinity.
        approx(roic_return(Some(1000.0), Some(30.0), Some(25.0), Some(0.0), Some(10.0), Some(200.0)), 12.0);
        // …and a missing net_debt leg likewise leaves IC unknown -> assets, not a fabricated unlevered 0
        approx(roic_return(Some(1000.0), Some(30.0), Some(25.0), Some(50.0), Some(10.0), None), 12.0);
        // no assets to fall back on either -> None
        assert_eq!(roic_return(Some(1000.0), Some(30.0), Some(25.0), Some(0.0), None, Some(200.0)), None);
        assert_eq!(roic_return(Some(1000.0), Some(30.0), Some(25.0), Some(0.0), Some(0.0), Some(200.0)), None);
        // NI and ROA disagreeing in sign implies negative assets — impossible, so bad data -> None
        assert_eq!(roic_return(Some(1000.0), Some(30.0), Some(25.0), Some(0.0), Some(-10.0), Some(200.0)), None);

        // a genuine loss-maker keeps a real NEGATIVE ROIC (both signs agree -> equity stays POSITIVE):
        // NI −50 ÷ ROE −25% -> equity +200, +300 net debt -> IC 500, EBIT −80 -> −16.0%
        approx(roic_return(Some(1000.0), Some(-8.0), Some(-5.0), Some(-25.0), Some(4.0), Some(300.0)), -16.0);
    }

    /// (#43) `roic` rides the same `fund_as_of` join as every other level, so a filing made AFTER the
    /// cutoff can never reach it — the look-ahead guard the whole backtest rests on.
    #[test]
    fn roic_is_as_of_and_selectable() {
        let r = |y: i32, op: f64| FundRow {
            filed: NaiveDate::from_ymd_opt(y, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y - 1, 12, 31).unwrap(),
            revenue: Some(1000.0),
            op_margin: Some(op),
            net_margin: Some(7.0),
            roe: Some(35.0),
            roa: Some(5.0),
            net_debt: Some(400.0),
            ..Default::default()
        };
        let rows = vec![r(2023, 12.0), r(2024, 60.0)]; // the 2024 filing would print 100%, not 20%
        let after = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let before = NaiveDate::from_ymd_opt(2023, 6, 1).unwrap();
        assert_eq!(fund_factors(&rows, after, 5).roic.map(|v| v.round()), Some(100.0));
        assert_eq!(fund_factors(&rows, before, 5).roic.map(|v| v.round()), Some(20.0), "the 2024 filing must not leak");
        assert_eq!(fund_factors(&[], after, 5).roic, None); // no coverage -> neutral, never 0
        // and the name `growth_fund_extra` routes on reaches the field
        assert_eq!(select_fund_factor(&fund_factors(&rows, before, 5), "roic").map(|v| v.round()), Some(20.0));
    }

    /// (Item 3) `composite_factor` = mean of the factors that are `Some`; <2 present -> None (a 1-factor
    /// composite would just be that factor, so route it directly instead). insider_net_buys is NOT in the
    /// blend (different units / source), only the six FMP-derived growth factors.
    #[test]
    fn composite_factor_means_present() {
        let two = FundFactors { rev_cagr: Some(10.0), op_margin: Some(20.0), ..Default::default() };
        assert_eq!(composite_factor(&two), Some(15.0)); // mean(10,20)
        let one = FundFactors { eps_growth: Some(9.0), ..Default::default() };
        assert_eq!(composite_factor(&one), None); // only 1 factor -> None
        assert_eq!(composite_factor(&FundFactors::default()), None); // nothing -> None
    }

    /// `annual_rollup`: quarters group by period_end YEAR (newest first), revenue + eps SUM, margins are
    /// revenue-weighted, and an incomplete year reports its real `quarters` count so the print layer flags it.
    #[test]
    fn annual_rollup_groups_and_weights() {
        let q = |y: i32, m: u32, rev: f64, gm: f64, eps: f64| FundRow {
            period_end: NaiveDate::from_ymd_opt(y, m, 28).unwrap(),
            revenue: Some(rev),
            gross_margin: Some(gm),
            eps: Some(eps),
            ..Default::default()
        };
        // 2022: 4 quarters; 2023: 3 quarters (partial). Out of order on purpose.
        let rows = vec![
            q(2022, 3, 100.0, 40.0, 1.0),
            q(2023, 9, 200.0, 60.0, 4.0),
            q(2022, 6, 100.0, 50.0, 2.0),
            q(2023, 3, 200.0, 50.0, 3.0),
            q(2022, 9, 200.0, 50.0, 1.5),
            q(2022, 12, 100.0, 50.0, 1.5),
            q(2023, 6, 200.0, 55.0, 3.5),
        ];
        let out = annual_rollup(&rows);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].year, 2023); // newest first
        assert_eq!(out[1].year, 2022);
        // 2022 revenue = 100+100+200+100 = 500; eps summed = 6.0; 4 quarters
        assert_eq!(out[1].revenue, 500.0);
        assert_eq!(out[1].eps, Some(6.0));
        assert_eq!(out[1].quarters, 4);
        // 2022 gross margin = Σ(gm·rev)/Σrev = (40·100+50·100+50·200+50·100)/500 = 24000/500 = 48.0
        assert!((out[1].gross_margin.unwrap() - 48.0).abs() < 1e-9);
        // 2023 is the partial year: 3 quarters, revenue 600, eps 10.5
        assert_eq!(out[0].quarters, 3);
        assert_eq!(out[0].revenue, 600.0);
        assert_eq!(out[0].eps, Some(10.5));
        // a missing margin/eps drops out, never fabricates 0
        let sparse = vec![FundRow { period_end: NaiveDate::from_ymd_opt(2024, 3, 28).unwrap(), revenue: Some(10.0), ..Default::default() }];
        let s = annual_rollup(&sparse);
        assert_eq!(s[0].gross_margin, None);
        assert_eq!(s[0].eps, None);
        assert_eq!(s[0].revenue, 10.0);
    }

    /// The one-year split guard's two edges: no prior share base is nothing to judge (keep the value), and
    /// a share step of EXACTLY 40% is still a buyback or an issue, not a split (`> 40`, not `>= 40`).
    #[test]
    fn eps_yoy_keeps_the_value_at_both_split_edges() {
        assert_eq!(eps_yoy_split_safe(Some(2.0), Some(1.0), Some(100.0), Some(0.0)), Some(100.0));
        assert_eq!(eps_yoy_split_safe(Some(2.0), Some(1.0), Some(60.0), Some(100.0)), Some(100.0));
        assert_eq!(eps_yoy_split_safe(Some(2.0), Some(1.0), Some(200.0), Some(100.0)), None, "a 2:1 split is");
        assert_eq!(eps_yoy_split_safe(Some(-1.0), Some(-2.0), None, None), Some(50.0), "(#602) a loss halving is growth");
    }

    /// `eps_growth` spans `yrs` years, so its split guard walks CONSECUTIVE rows instead of testing the
    /// endpoints — an endpoint test gets both directions wrong (a 2:1 spread over 5y annualizes to
    /// +14.9% and slips through; a real 10%/yr buyback stacks to -41% and gets wrongly flagged).
    #[test]
    fn eps_growth_survives_buybacks_and_dies_on_splits() {
        let r = |y: i32, eps: f64, shares: f64| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            eps: Some(eps),
            shares: Some(shares),
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
        // MNST's real as-reported EPS chain, 2:1 split in early 2024 (shares 100 -> 200 at FY2023).
        // Endpoints 2.64 -> 1.94 read as -6.0%/yr; the truth is roughly +8.0%/yr.
        let mnst = vec![
            r(2020, 2.64, 100.0), r(2021, 2.57, 100.0), r(2022, 2.23, 100.0),
            r(2023, 1.54, 200.0), r(2024, 1.49, 200.0), r(2025, 1.94, 200.0),
        ];
        assert_eq!(fund_factors(&mnst, cutoff, 5).eps_growth, None);
        // Same EPS chain, no split anywhere -> the decline is REAL and must still be reported.
        let real: Vec<FundRow> = mnst.iter().map(|x| FundRow { shares: Some(100.0), ..x.clone() }).collect();
        assert!(fund_factors(&real, cutoff, 5).eps_growth.unwrap() < 0.0);
        // The false positive an endpoint test would create: 10%/yr buyback = -41% cumulative over 5y,
        // every single step a legitimate -10%. EPS growth must survive.
        let buyback = vec![
            r(2020, 2.00, 100.0), r(2021, 2.30, 90.0), r(2022, 2.70, 81.0),
            r(2023, 3.10, 72.9), r(2024, 3.50, 65.61), r(2025, 4.00, 59.05),
        ];
        assert!(fund_factors(&buyback, cutoff, 5).eps_growth.unwrap() > 0.0);
        // No share counts at all -> nothing to judge -> keep the value.
        let noshares: Vec<FundRow> = mnst.iter().map(|x| FundRow { shares: None, ..x.clone() }).collect();
        assert!(fund_factors(&noshares, cutoff, 5).eps_growth.is_some());
    }

    /// (same-filing comparatives) The PRIMARY `eps_growth` path: compound each year's own same-filing
    /// ratio instead of dividing two endpoints that sit on different share bases. TPL's real chain,
    /// straight off `companyconcept` — it split 3-for-1 in BOTH 2024 and 2025, so the FY2024 and FY2025
    /// filings restate their comparatives (17.59 = 52.77/3, 6.573 = 19.72/3) while the stored rows keep
    /// each year at its original basis. Endpoint-wise that is 6.97 over 22.70 = -21.0%/yr; the truth is
    /// +22.6%/yr, and the old guard could only ever blank it, never measure it.
    #[test]
    fn eps_growth_chains_same_filing_steps_across_splits() {
        let r = |y: i32, eps: f64, prior: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 20).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            eps: Some(eps),
            prior_eps: prior,
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
        let tpl = vec![
            r(2020, 22.70, None),          // oldest in window: its own prior is outside it
            r(2021, 34.83, Some(22.70)),   // +53.4%
            r(2022, 57.77, Some(34.83)),   // +65.9%
            r(2023, 52.77, Some(57.77)),   //  -8.7%
            r(2024, 19.72, Some(17.59)),   // +12.1%  <- comparative restated /3
            r(2025, 6.97, Some(6.573)),    //  +6.1%  <- restated /3 again
        ];
        let chained = fund_factors(&tpl, cutoff, 5).eps_growth.expect("chain complete");
        assert!((chained - 22.6).abs() < 0.1, "{chained}");
        // Same rows without comparatives -> the endpoint fallback, which is the -21.0%/yr lie. Pinned
        // so the two paths can never be confused for each other.
        let no_prior: Vec<FundRow> = tpl.iter().map(|x| FundRow { prior_eps: None, ..x.clone() }).collect();
        let endpoint = fund_factors(&no_prior, cutoff, 5).eps_growth.expect("no shares -> nothing to guard");
        assert!((endpoint + 21.0).abs() < 0.1, "{endpoint}");
        // One broken link (a loss year) drops the whole chain to that fallback rather than compounding
        // a partial window — 4 steps annualized over 5 years would understate growth by construction.
        let mut gap = tpl.clone();
        gap[3] = FundRow { eps: Some(-1.0), ..gap[3].clone() };
        assert!(fund_factors(&gap, cutoff, 5).eps_growth.unwrap() < 0.0);
        // buyback_yield reads the same comparative: shares 100 -> 300 across a 3:1 whose prior was
        // restated to 303 is a 1% BUYBACK, not a 200% issuance.
        let split_row = vec![FundRow {
            filed: NaiveDate::from_ymd_opt(2026, 2, 20).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2025, 12, 31).unwrap(),
            shares: Some(300.0),
            prior_shares: Some(303.0),
            ..Default::default()
        }];
        let bb = fund_factors(&split_row, cutoff, 5).buyback_yield.expect("comparative present");
        assert!((bb - 0.99).abs() < 0.01, "{bb}");
    }

    /// The three PRINTED columns as probeable factors: `rev_yoy` (the fast leg `rev_accel` used to
    /// swallow), `eps_yoy` (off the row's OWN comparative, so a split can't fake it — the whole point
    /// of the same-filing work) and `net_margin` (a LEVEL that had never been carried at all; only its
    /// above-the-line twin `op_margin` was ever measured). All three are 1-row or 2-row reads, so they
    /// populate where the `yrs`-lookback factors beside them are still None.
    #[test]
    fn printed_columns_are_probeable_factors() {
        let row = |y: i32, revenue: f64, eps: f64, prior_eps: Option<f64>, nm: f64| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 20).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            revenue: Some(revenue),
            eps: Some(eps),
            prior_eps,
            net_margin: Some(nm),
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
        // TPL's real last two years: revenue 705.8M -> 798.2M, EPS 6.97 against a comparative of 6.573
        // that the SAME filing restated after the second 3-for-1. The row BELOW it still says 19.72.
        let rows = vec![row(2024, 705.8, 19.72, Some(17.59), 64.3), row(2025, 798.2, 6.97, Some(6.573), 60.3)];
        let f = fund_factors(&rows, cutoff, 5);
        assert!((f.rev_yoy.unwrap() - 13.09).abs() < 0.01, "{:?}", f.rev_yoy);
        assert!((f.eps_yoy.unwrap() - 6.04).abs() < 0.01, "cross-filing would read -64.7%: {:?}", f.eps_yoy);
        assert_eq!(f.net_margin, Some(60.3));
        // the 5y factors beside them are still None on this 2-row history — that asymmetry is why the
        // printed columns get their own probe rows instead of being read off rev_cagr/eps_growth
        assert_eq!(f.rev_cagr, None);
        assert_eq!(f.eps_growth, None);
        // every one of them is reachable by NAME, which is what `growth_fund_extra` selects on
        assert_eq!(select_fund_factor(&f, "rev_yoy"), f.rev_yoy);
        assert_eq!(select_fund_factor(&f, "eps_yoy"), f.eps_yoy);
        assert_eq!(select_fund_factor(&f, "net_margin"), Some(60.3));
        // net_margin is NOT op_margin: below-the-line items live only in the former, and op_margin is
        // the one that measured rho -0.23 — reading them as interchangeable is the mistake to prevent
        assert_eq!(f.op_margin, None, "these rows carry no op_margin");
        // no comparative -> the guarded cross-filing fallback, which blanks a split-sized share jump
        let no_prior: Vec<FundRow> = rows
            .iter()
            .map(|r| FundRow { prior_eps: None, shares: Some(if r.period_end.year() == 2025 { 69.0 } else { 23.0 }), ..r.clone() })
            .collect();
        assert_eq!(fund_factors(&no_prior, cutoff, 5).eps_yoy, None, "+200% shares -> split guard blanks it");
    }

    /// (V) `eps_never_reported` is a FILER-level fact, read off the whole `rows` slice — deliberately NOT
    /// through `fund_as_of` like every other field here. THE ANTI-SKEW ASSERT: an as-of version would say
    /// "true" at an early cutoff and "false" at a late one for the same name, which gates it in the
    /// backtest and passes it live. Both callers hand `fund_factors` the identical full series, so the
    /// only way the two lanes can agree is for this to ignore the cutoff entirely.
    #[test]
    fn eps_never_reported_is_filer_level_not_as_of() {
        let r = |y: i32, eps: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            revenue: Some(100.0),
            eps,
            ..Default::default()
        };
        let early = NaiveDate::from_ymd_opt(2021, 6, 1).unwrap();
        let late = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
        // Visa's shape after the instance fallback: EPS only on the newest three years, because ONE 10-K
        // is what the fallback reads. At `early` not a single EPS row is filed yet.
        let partial = vec![r(2019, None), r(2020, None), r(2023, Some(8.28)), r(2024, Some(9.73)), r(2025, Some(10.20))];
        assert!(!fund_factors(&partial, early, 5).eps_never_reported, "an as-of read would say TRUE here — that is the skew");
        assert!(!fund_factors(&partial, late, 5).eps_never_reported);
        // ARES: no per-share element in any filing, at any cutoff. THIS is what the gate cuts.
        let none_ever = vec![r(2023, None), r(2024, None), r(2025, None)];
        assert!(fund_factors(&none_ever, early, 5).eps_never_reported);
        assert!(fund_factors(&none_ever, late, 5).eps_never_reported);
        // no rows at all is NO COVERAGE, not "never reports" — every ETF, every coin, every uncovered
        // filer lands here, and gating them would turn a data gap into a verdict.
        assert!(!fund_factors(&[], late, 5).eps_never_reported, "an empty series must never read as a gate-able fact");
    }

    /// (round 109) `margin_stability` = negated sample stddev of net_margin over the as-of rows:
    /// 10/20/30 -> mean 20, sample variance 100, std 10 -> factor −10. Fewer than 3 values -> None
    /// (2 points define a line, not a dispersion), and rows filed after the cutoff never leak in.
    #[test]
    fn margin_stability_stddev() {
        let r = |y: i32, nm: f64| FundRow {
            filed: NaiveDate::from_ymd_opt(y, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y - 1, 12, 31).unwrap(),
            net_margin: Some(nm),
            ..Default::default()
        };
        let rows = vec![r(2022, 10.0), r(2023, 20.0), r(2024, 30.0)];
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let f = fund_factors(&rows, cutoff, 5);
        assert!((f.margin_stability.unwrap() + 10.0).abs() < 1e-9);
        // `yrs` 2 takes exactly the 3 rows it needs: the window is yrs + 1, never yrs − 1 or yrs
        assert!((fund_factors(&rows, cutoff, 2).margin_stability.unwrap() + 10.0).abs() < 1e-9);
        // only 2 net_margin values -> None
        assert_eq!(fund_factors(&rows[..2], cutoff, 5).margin_stability, None);
        // as-of guard: cutoff before the 2024 filing leaves 2 rows -> None, no look-ahead
        assert_eq!(fund_factors(&rows, NaiveDate::from_ymd_opt(2023, 6, 1).unwrap(), 5).margin_stability, None);
    }

    /// (P2) `accrual_gap` = −(eps − fcf/share) / max(|eps|, 0.5), with fcf/share derived from the row's
    /// own fcf_margin, revenue and diluted share count. Zero when the profit is exactly cash-backed,
    /// negative when earnings run ahead of cash, POSITIVE when cash runs ahead of earnings — the sign
    /// is what makes it usable as a high-is-safer factor next to the round-107 levels.
    ///
    /// The floor is pinned too, because without it a filer earning a rounding error a share reports an
    /// enormous gap off an economically meaningless denominator.
    #[test]
    fn accrual_gap_is_negated_and_floored() {
        let r = |revenue: f64, fcf_margin: f64, eps: f64, shares: f64| FundRow {
            filed: NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2023, 12, 31).unwrap(),
            revenue: Some(revenue),
            fcf_margin: Some(fcf_margin),
            eps: Some(eps),
            shares: Some(shares),
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let gap = |row: FundRow| fund_factors(&[row], cutoff, 5).accrual_gap;

        // 1000 revenue at a 30% FCF margin = 300 of cash over 100 shares = 3.00/share, against 3.00 of
        // EPS: every cent of the reported profit arrived as cash.
        assert!(gap(r(1000.0, 30.0, 3.0, 100.0)).unwrap().abs() < 1e-9);
        // same earnings, a sixth of the cash -> (3.00 − 0.50)/3.00 = 0.833 of the profit is an accrual
        assert!((gap(r(1000.0, 5.0, 3.0, 100.0)).unwrap() + 0.8333333333).abs() < 1e-9);
        // cash AHEAD of earnings reads positive — a depreciating-asset filer is not penalised for it
        assert!((gap(r(1000.0, 30.0, 1.0, 100.0)).unwrap() - 2.0).abs() < 1e-9);
        // the floor: 0.10 of EPS and no cash is −0.2 (denominator 0.5), NOT the −1.0 the raw ratio gives
        assert!((gap(r(1000.0, 0.0, 0.1, 100.0)).unwrap() + 0.2).abs() < 1e-9);

        // any missing leg is None, never a fabricated 0 — the FMP free tier leaves fcf_margin empty,
        // and a 0 there would read as "perfectly cash-backed" on every name it covers
        assert_eq!(gap(FundRow { fcf_margin: None, ..r(1000.0, 30.0, 3.0, 100.0) }), None);
        assert_eq!(gap(FundRow { eps: None, ..r(1000.0, 30.0, 3.0, 100.0) }), None);
        assert_eq!(gap(FundRow { shares: None, ..r(1000.0, 30.0, 3.0, 100.0) }), None);
        assert_eq!(gap(FundRow { revenue: None, ..r(1000.0, 30.0, 3.0, 100.0) }), None);
        assert_eq!(gap(FundRow { shares: Some(0.0), ..r(1000.0, 30.0, 3.0, 100.0) }), None);

        // as-of guard: a cutoff before the filing date must not see the row at all
        assert_eq!(
            fund_factors(&[r(1000.0, 5.0, 3.0, 100.0)], NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(), 5).accrual_gap,
            None
        );
    }

    /// (P3) `asset_growth` is `rev_cagr`'s annualiser and positivity guard pointed at total assets, then
    /// NEGATED. A balance sheet that doubled over 5 years must rank BELOW a flat one, which is the whole
    /// reason the sign is flipped — every other factor in the struct reads high = safer and a raw growth
    /// rate would silently invert against them in `composite` and in any reject-the-bottom probe.
    #[test]
    fn asset_growth_is_negated_and_shares_rev_cagr_s_guards() {
        let r = |y: i32, assets: Option<f64>, revenue: f64| FundRow {
            filed: NaiveDate::from_ymd_opt(y, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y - 1, 12, 31).unwrap(),
            assets,
            revenue: Some(revenue),
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        // assets 1000 -> 2000 over the 5y lookback, revenue flat: the expansion is invisible to rev_cagr
        let rows = vec![r(2019, Some(1000.0), 500.0), r(2024, Some(2000.0), 500.0)];
        let f = fund_factors(&rows, cutoff, 5);
        let doubled = f.asset_growth.unwrap();
        assert!((doubled + cagr(100.0, 5.0)).abs() < 1e-9, "must be the NEGATED 5y CAGR, got {doubled}");
        assert!(doubled < 0.0, "a doubling balance sheet must rank low, not high");
        assert_eq!(f.rev_cagr, Some(0.0), "flat revenue — the term that already exists cannot see this");

        // a SHRINKING asset base ranks high: the sign flip has to work in both directions
        let shrunk = vec![r(2019, Some(2000.0), 500.0), r(2024, Some(1000.0), 500.0)];
        assert!(fund_factors(&shrunk, cutoff, 5).asset_growth.unwrap() > 0.0);

        // same `grow` guard as rev_cagr: a missing or non-positive base is None, never a garbage ratio
        assert_eq!(fund_factors(&[r(2019, None, 500.0), r(2024, Some(2000.0), 500.0)], cutoff, 5).asset_growth, None);
        assert_eq!(fund_factors(&[r(2019, Some(0.0), 500.0), r(2024, Some(2000.0), 500.0)], cutoff, 5).asset_growth, None);
        // and the look-ahead guard: with no row old enough to anchor the lookback there is no growth
        assert_eq!(fund_factors(&[r(2024, Some(2000.0), 500.0)], cutoff, 5).asset_growth, None);
    }

    /// (#532) `rnd_growth` is the R&D change over 3 years on the revenue 3 years back: R&D 10 on revenue
    /// 100, then 16 on 200, reads +6. No old R&D, a non-positive old revenue, or no row 3y back is None.
    #[test]
    fn rnd_growth_is_three_year_rnd_change_over_old_revenue() {
        let r = |y: i32, rev: f64, rnd: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            revenue: Some(rev),
            rnd_margin: rnd,
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let g = |rows: &[FundRow]| fund_factors(rows, cutoff, 5).rnd_growth;
        assert!((g(&[r(2020, 100.0, Some(10.0)), r(2023, 200.0, Some(8.0))]).unwrap() - 6.0).abs() < 1e-9);
        assert_eq!(g(&[r(2020, 100.0, None), r(2023, 200.0, Some(8.0))]), None);
        assert_eq!(g(&[r(2020, 0.0, Some(10.0)), r(2023, 200.0, Some(8.0))]), None);
        assert_eq!(g(&[r(2021, 100.0, Some(10.0)), r(2023, 200.0, Some(8.0))]), None); // filed 2022-02: inside the 3y
    }

    /// (#533) `low_dro` is receivables days negated: receivables at 20% of revenue are 73 days, so −73.
    /// No receivables tag, or a financial row, is None.
    #[test]
    fn low_dro_is_negated_receivables_days() {
        let r = |rec: Option<f64>, financial: bool| FundRow {
            filed: NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2023, 12, 31).unwrap(),
            rec_margin: rec,
            financial,
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let d = |row: FundRow| fund_factors(&[row], cutoff, 5).low_dro;
        assert!((d(r(Some(20.0), false)).unwrap() + 73.0).abs() < 1e-9);
        assert_eq!(d(r(None, false)), None);
        assert_eq!(d(r(Some(20.0), true)), None);
    }

    /// (#549) `capex_light` is capex ÷ OCF negated: OCF 20% and FCF 19% of revenue spend 1 of 20 on capex,
    /// so −5 (NVDA's shape). OCF at zero or below, a missing leg, or a financial row is None.
    #[test]
    fn capex_light_is_negated_capex_over_ocf() {
        let r = |ocf: Option<f64>, fcf: Option<f64>, financial: bool| FundRow {
            filed: NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2023, 12, 31).unwrap(),
            ocf_margin: ocf,
            fcf_margin: fcf,
            financial,
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let c = |row: FundRow| fund_factors(&[row], cutoff, 5).capex_light;
        assert!((c(r(Some(20.0), Some(19.0), false)).unwrap() + 5.0).abs() < 1e-9);
        assert!((c(r(Some(10.0), Some(-5.0), false)).unwrap() + 150.0).abs() < 1e-9, "capex past OCF reads below −100");
        assert_eq!(c(r(Some(0.0), Some(-5.0), false)), None);
        assert_eq!(c(r(Some(-3.0), Some(-5.0), false)), None);
        assert_eq!(c(r(None, Some(19.0), false)), None);
        assert_eq!(c(r(Some(20.0), None, false)), None);
        assert_eq!(c(r(Some(20.0), Some(19.0), true)), None);
    }

    /// (#1278) `share_iss_5y` is the 5y share count CAGR negated: 100 down to 90 reads +2.09 (a buyback
    /// ranks high), 100 up to 110 reads below 0. No row 5 years back, a zero count, or a ratio past
    /// 1.4^5 (a unit slip) is None.
    #[test]
    fn share_iss_5y_is_negated_share_count_cagr() {
        let r = |y: i32, shares: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            shares,
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let s = |old: Option<f64>, new: Option<f64>| fund_factors(&[r(2018, old), r(2023, new)], cutoff, 5).share_iss_5y;
        let bought = s(Some(100.0), Some(90.0)).unwrap();
        assert!((bought + cagr(-10.0, 5.0)).abs() < 1e-9, "must be the NEGATED 5y CAGR, got {bought}");
        assert!(bought > 0.0);
        assert!(s(Some(100.0), Some(110.0)).unwrap() < 0.0, "issuance ranks low");
        assert_eq!(s(Some(100.0), Some(3200.0)), None);
        assert_eq!(s(Some(100.0), Some(0.0)), None);
        assert_eq!(s(None, Some(90.0)), None);
        assert_eq!(fund_factors(&[r(2020, Some(100.0)), r(2023, Some(90.0))], cutoff, 5).share_iss_5y, None);
    }

    /// (#1278) `netdebt_assets` is net debt over total assets negated: net debt 50 on assets 200 reads
    /// −25, net cash 50 reads +25. A missing leg or a non-positive asset base is None.
    #[test]
    fn netdebt_assets_is_negated_net_debt_over_assets() {
        let r = |nd: Option<f64>, assets: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2023, 12, 31).unwrap(),
            net_debt: nd,
            assets,
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let n = |row: FundRow| fund_factors(&[row], cutoff, 5).netdebt_assets;
        assert!((n(r(Some(50.0), Some(200.0))).unwrap() + 25.0).abs() < 1e-9);
        assert!((n(r(Some(-50.0), Some(200.0))).unwrap() - 25.0).abs() < 1e-9);
        assert_eq!(n(r(Some(50.0), Some(0.0))), None);
        assert_eq!(n(r(Some(50.0), Some(-200.0))), None);
        assert_eq!(n(r(None, Some(200.0))), None);
        assert_eq!(n(r(Some(50.0), None)), None);
    }

    /// (#1278) `eps_streak` counts the fiscal years, newest first, whose EPS beat the prior year as the
    /// same filing stated it. A flat year or a missing year ends the run, 8 is the cap, and fewer than 3
    /// fiscal years of rows is None.
    #[test]
    fn eps_streak_counts_rising_years_newest_first() {
        let r = |y: i32, eps: f64, prior: f64| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            eps: Some(eps),
            prior_eps: Some(prior),
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let k = |rows: &[FundRow]| fund_factors(rows, cutoff, 5).eps_streak;
        assert_eq!(k(&[r(2021, 2.0, 1.0), r(2022, 3.0, 2.0), r(2023, 4.0, 3.0)]), Some(3.0));
        assert_eq!(k(&[r(2021, 2.0, 1.0), r(2022, 3.0, 2.0), r(2023, 3.0, 3.0)]), Some(0.0), "a flat year is no rise");
        assert_eq!(k(&[r(2021, 2.0, 1.0), r(2022, 1.0, 2.0), r(2023, 4.0, 3.0)]), Some(1.0));
        assert_eq!(k(&[r(2022, 3.0, 2.0), r(2023, 4.0, 3.0)]), None);
        let ten: Vec<FundRow> = (2014..2024).map(|y| r(y, f64::from(y - 2000), f64::from(y - 2001))).collect();
        assert_eq!(k(&ten), Some(8.0));
        // 2022 missing: 2023 rises, then the run ends at the gap, even though 2021 rose too
        assert_eq!(k(&[r(2020, 2.0, 1.0), r(2021, 3.0, 2.0), r(2023, 4.0, 3.0)]), Some(1.0));
    }

    /// (#1287) `underdep` is minus the 3y D&A over 3y revenue: revenue 100/200/300 at a 10% operating
    /// margin with EBITDA 15/30/45 is D&A 5/10/15, 30 over 600, so it reads −5. A financial row, a year
    /// missing a leg, fewer than 3 years or a zero revenue sum is None.
    #[test]
    fn underdep_is_negated_three_year_da_over_revenue() {
        let r = |y: i32, rev: f64, ebitda: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            revenue: Some(rev),
            op_margin: Some(10.0),
            ebitda,
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let u = |rows: &[FundRow]| fund_factors(rows, cutoff, 5).underdep;
        let three = [r(2021, 100.0, Some(15.0)), r(2022, 200.0, Some(30.0)), r(2023, 300.0, Some(45.0))];
        assert!((u(&three).unwrap() + 5.0).abs() < 1e-9);
        let bank: Vec<FundRow> = three.iter().map(|x| FundRow { financial: true, ..x.clone() }).collect();
        assert_eq!(u(&bank), None);
        assert_eq!(u(&[three[0].clone(), r(2022, 200.0, None), three[2].clone()]), None);
        assert_eq!(u(&three[1..]), None);
        assert_eq!(u(&[r(2021, 0.0, Some(1.0)), r(2022, 0.0, Some(1.0)), r(2023, 0.0, Some(1.0))]), None);
    }

    /// (#1290) `ocf_at_chg` is OCF over assets now minus a fiscal year back: a 20% cash margin on 100 of
    /// revenue over 200 of assets is 10, and 15% the year before is 7.5, so 2.5 points. `capex_abn` is
    /// capex over revenue (OCF minus FCF margin) against its 3y mean: 10 over a 5 mean reads +100%. A
    /// financial row, a missing leg, fewer than 4 years or a non-positive mean is None.
    #[test]
    fn ocf_change_and_abnormal_capex_read_own_history() {
        let r = |y: i32, ocf: f64, fcf: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            revenue: Some(100.0),
            assets: Some(200.0),
            ocf_margin: Some(ocf),
            fcf_margin: fcf,
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let f = |rows: &[FundRow]| {
            let x = fund_factors(rows, cutoff, 5);
            (x.ocf_at_chg, x.capex_abn)
        };
        let four = [r(2020, 15.0, Some(10.0)), r(2021, 15.0, Some(10.0)), r(2022, 15.0, Some(10.0)), r(2023, 20.0, Some(10.0))];
        let (o, c) = f(&four);
        assert!((o.unwrap() - 2.5).abs() < 1e-9);
        assert!((c.unwrap() - 100.0).abs() < 1e-9);
        let bank: Vec<FundRow> = four.iter().map(|x| FundRow { financial: true, ..x.clone() }).collect();
        assert_eq!(f(&bank), (None, None));
        assert_eq!(f(&[four[0].clone(), four[1].clone(), r(2022, 15.0, None), four[3].clone()]).1, None, "a year missing FCF");
        let (o, c) = f(&four[1..]);
        assert!((o.unwrap() - 2.5).abs() < 1e-9, "the change needs only two years");
        assert_eq!(c, None, "the mean needs three earlier years");
        let flat = [r(2020, 10.0, Some(10.0)), r(2021, 10.0, Some(10.0)), r(2022, 10.0, Some(10.0)), r(2023, 20.0, Some(10.0))];
        assert_eq!(f(&flat).1, None, "a zero capex mean is no ratio");
        assert_eq!(f(&[FundRow { assets: Some(0.0), ..four[2].clone() }, four[3].clone()]).0, None, "a zero asset base");
    }

    /// (#1353) `capx_gr3` is capex now over capex 3 fiscal years back, minus 1: 5 % of 100 in 2020 is 5, and 10 %
    /// of 200 in 2023 is 20, so +300 %. A bank keeps its value (JKP filters none); a missing leg, no row 3 fiscal
    /// years back or a zero old capex is None.
    #[test]
    fn capex_growth_reads_three_fiscal_years_back() {
        let r = |y: i32, rev: f64, ocf: f64, fcf: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            revenue: Some(rev),
            ocf_margin: Some(ocf),
            fcf_margin: fcf,
            ..Default::default()
        };
        let g = |rows: &[FundRow]| fund_factors(rows, NaiveDate::from_ymd_opt(2024, 6, 1).unwrap(), 5).capx_gr3;
        let rows = [r(2020, 100.0, 15.0, Some(10.0)), r(2023, 200.0, 20.0, Some(10.0))];
        assert!((g(&rows).unwrap() - 300.0).abs() < 1e-9);
        let bank: Vec<FundRow> = rows.iter().map(|x| FundRow { financial: true, ..x.clone() }).collect();
        assert!((g(&bank).unwrap() - 300.0).abs() < 1e-9, "JKP keeps every firm");
        assert_eq!(g(&[r(2020, 100.0, 15.0, None), rows[1].clone()]), None, "the old year misses FCF");
        assert_eq!(g(&rows[1..]), None, "no row 3 fiscal years back");
        assert_eq!(g(&[r(2020, 100.0, 10.0, Some(10.0)), rows[1].clone()]), None, "a zero old capex is no ratio");
    }

    /// (#1413) `noa_gr1a` is NOA now minus a fiscal year back, over that year's assets: 30 of net debt plus 200 of
    /// book (a 10 % margin on 200 of revenue at a 10 % ROE) is 230 in 2023, 20 plus 100 is 120 in 2022, and 110 over
    /// 2022's 220 of assets is +50 %. A bank keeps its value (JKP filters none); no row a fiscal year back, a missing
    /// leg or ROE 0 is None, never 0.
    #[test]
    fn noa_growth_reads_a_fiscal_year_back_over_lagged_assets() {
        let r = |y: i32, nd: f64, rev: f64, roe: Option<f64>, assets: f64| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            net_debt: Some(nd),
            net_margin: Some(10.0),
            revenue: Some(rev),
            roe,
            assets: Some(assets),
            ..Default::default()
        };
        let g = |rows: &[FundRow]| fund_factors(rows, NaiveDate::from_ymd_opt(2024, 6, 1).unwrap(), 5).noa_gr1a;
        let rows = [r(2022, 20.0, 100.0, Some(10.0), 220.0), r(2023, 30.0, 200.0, Some(10.0), 900.0)];
        assert!((g(&rows).unwrap() - 50.0).abs() < 1e-9);
        let bank: Vec<FundRow> = rows.iter().map(|x| FundRow { financial: true, ..x.clone() }).collect();
        assert!((g(&bank).unwrap() - 50.0).abs() < 1e-9, "JKP keeps every firm");
        let shrank = [rows[0].clone(), r(2023, -40.0, 200.0, Some(10.0), 900.0)];
        assert!((g(&shrank).unwrap() - 40.0 / 220.0 * 100.0).abs() < 1e-9, "net cash counts against NOA");
        assert_eq!(g(&rows[1..]), None, "no row a fiscal year back");
        assert_eq!(g(&[r(2022, 20.0, 100.0, None, 220.0), rows[1].clone()]), None, "the old year misses ROE");
        assert_eq!(g(&[r(2022, 20.0, 100.0, Some(0.0), 220.0), rows[1].clone()]), None, "ROE 0 is no book");
    }

    /// (#1415) `nfna_gr1a` is NFNA now minus a fiscal year back, over NOW's assets: 10 of short-term investments
    /// less 30 of debt is -20 in 2023, 5 less 80 is -75 in 2022, and 55 over 2023's 220 of assets is +25 % (2022's
    /// 900 would read 6.1 %). A bank keeps its value (JKP filters none); a missing sti reads 0; no row a fiscal year
    /// back, a missing debt or zero assets is None, never 0.
    #[test]
    fn nfna_growth_reads_a_fiscal_year_back_over_current_assets() {
        let r = |y: i32, sti: Option<f64>, debt: Option<f64>, assets: f64| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            sti,
            debt,
            assets: Some(assets),
            ..Default::default()
        };
        let g = |rows: &[FundRow]| fund_factors(rows, NaiveDate::from_ymd_opt(2024, 6, 1).unwrap(), 5).nfna_gr1a;
        let rows = [r(2022, Some(5.0), Some(80.0), 900.0), r(2023, Some(10.0), Some(30.0), 220.0)];
        assert!((g(&rows).unwrap() - 25.0).abs() < 1e-9);
        let bank: Vec<FundRow> = rows.iter().map(|x| FundRow { financial: true, ..x.clone() }).collect();
        assert!((g(&bank).unwrap() - 25.0).abs() < 1e-9, "JKP keeps every firm");
        let no_sti = [r(2022, None, Some(80.0), 900.0), r(2023, None, Some(30.0), 220.0)];
        assert!((g(&no_sti).unwrap() - 50.0 / 220.0 * 100.0).abs() < 1e-9, "a missing sti reads 0");
        assert_eq!(g(&rows[1..]), None, "no row a fiscal year back");
        assert_eq!(g(&[r(2022, Some(5.0), None, 900.0), rows[1].clone()]), None, "the old year misses debt");
        assert_eq!(g(&[rows[0].clone(), r(2023, Some(10.0), Some(30.0), 0.0)]), None, "zero assets is no ratio");
    }

    /// (#1417) `dbnetis_at` is total debt now minus a fiscal year back, over NOW's assets: 85 of debt in 2023 less 30
    /// in 2022 is 55, and 55 over 2023's 220 of assets is +25 % (2022's 900 would read 6.1 %). A bank keeps its value
    /// (JKP filters none); debt paid down reads negative; no row a fiscal year back, a missing debt in either year or
    /// zero assets is None, never 0.
    #[test]
    fn debt_issuance_reads_a_fiscal_year_back_over_current_assets() {
        let r = |y: i32, debt: Option<f64>, assets: f64| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            debt,
            assets: Some(assets),
            ..Default::default()
        };
        let g = |rows: &[FundRow]| fund_factors(rows, NaiveDate::from_ymd_opt(2024, 6, 1).unwrap(), 5).dbnetis_at;
        let rows = [r(2022, Some(30.0), 900.0), r(2023, Some(85.0), 220.0)];
        assert!((g(&rows).unwrap() - 25.0).abs() < 1e-9);
        let bank: Vec<FundRow> = rows.iter().map(|x| FundRow { financial: true, ..x.clone() }).collect();
        assert!((g(&bank).unwrap() - 25.0).abs() < 1e-9, "JKP keeps every firm");
        let paid = [rows[0].clone(), r(2023, Some(8.0), 220.0)];
        assert!((g(&paid).unwrap() + 22.0 / 220.0 * 100.0).abs() < 1e-9, "a pay-down reads negative");
        assert_eq!(g(&rows[1..]), None, "no row a fiscal year back");
        assert_eq!(g(&[r(2022, None, 900.0), rows[1].clone()]), None, "the old year misses debt");
        assert_eq!(g(&[rows[0].clone(), r(2023, None, 220.0)]), None, "this year misses debt");
        assert_eq!(g(&[rows[0].clone(), r(2023, Some(85.0), 0.0)]), None, "zero assets is no ratio");
    }

    /// (#405) `gp_assets` is gross profit over total assets on the as-of row: a 40% margin on 100 of
    /// revenue against 200 of assets is 20%. A missing leg or a non-positive asset base is None, never 0.
    #[test]
    fn gp_assets_is_gross_profit_over_assets() {
        let r = |gm: Option<f64>, assets: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2023, 12, 31).unwrap(),
            gross_margin: gm,
            assets,
            revenue: Some(100.0),
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        assert_eq!(fund_factors(&[r(Some(40.0), Some(200.0))], cutoff, 5).gp_assets, Some(20.0));
        assert_eq!(fund_factors(&[r(None, Some(200.0))], cutoff, 5).gp_assets, None);
        assert_eq!(fund_factors(&[r(Some(40.0), None)], cutoff, 5).gp_assets, None);
        assert_eq!(fund_factors(&[r(Some(40.0), Some(0.0))], cutoff, 5).gp_assets, None);
        assert_eq!(fund_factors(&[r(Some(40.0), Some(-5.0))], cutoff, 5).gp_assets, None);
    }

    /// (#407) `cf_assets` is free cash flow over total assets on the as-of row: a 10% FCF margin on 100
    /// of revenue against 50 of assets is 20%. A missing leg or a non-positive asset base is None, never 0.
    #[test]
    fn cf_assets_is_free_cash_flow_over_assets() {
        let r = |fcf: Option<f64>, assets: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2023, 12, 31).unwrap(),
            fcf_margin: fcf,
            assets,
            revenue: Some(100.0),
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        assert_eq!(fund_factors(&[r(Some(10.0), Some(50.0))], cutoff, 5).cf_assets, Some(20.0));
        assert_eq!(fund_factors(&[r(Some(-10.0), Some(50.0))], cutoff, 5).cf_assets, Some(-20.0));
        assert_eq!(fund_factors(&[r(None, Some(50.0))], cutoff, 5).cf_assets, None);
        assert_eq!(fund_factors(&[r(Some(10.0), None)], cutoff, 5).cf_assets, None);
        assert_eq!(fund_factors(&[r(Some(10.0), Some(0.0))], cutoff, 5).cf_assets, None);
    }

    /// (#411) NOA and operating leverage off the as-of row: 20 of net debt plus 100 of book (a 10% net margin
    /// on 100 of revenue at a 10% ROE) over 200 of assets is 60%, negated to −60; costs of 80 (a 20% operating
    /// margin) over the same 200 are 40%. A missing leg, roe 0 or assets 0 is None, never 0.
    #[test]
    fn noa_and_op_leverage_off_the_as_of_row() {
        let r = |nd: Option<f64>, roe: Option<f64>, assets: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2023, 12, 31).unwrap(),
            net_debt: nd,
            net_margin: Some(10.0),
            roe,
            op_margin: Some(20.0),
            assets,
            revenue: Some(100.0),
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let f = fund_factors(&[r(Some(20.0), Some(10.0), Some(200.0))], cutoff, 5);
        assert_eq!((f.noa, f.op_leverage), (Some(-60.0), Some(40.0)));
        assert_eq!(fund_factors(&[r(Some(-20.0), Some(10.0), Some(200.0))], cutoff, 5).noa, Some(-40.0)); // net cash is leaner
        assert_eq!(fund_factors(&[r(None, Some(10.0), Some(200.0))], cutoff, 5).noa, None);
        assert_eq!(fund_factors(&[r(Some(20.0), None, Some(200.0))], cutoff, 5).noa, None);
        assert_eq!(fund_factors(&[r(Some(20.0), Some(0.0), Some(200.0))], cutoff, 5).noa, None);
        let flat = fund_factors(&[r(Some(20.0), Some(10.0), Some(0.0))], cutoff, 5);
        assert_eq!((flat.noa, flat.op_leverage), (None, None));
        let bare = fund_factors(&[r(Some(20.0), Some(10.0), None)], cutoff, 5);
        assert_eq!((bare.noa, bare.op_leverage), (None, None));
    }

    /// (#412) Every leg distinct and != 1, so any operator swap moves the total. The legs: DSRI 15/10 = 1.5,
    /// GMI 50/40 = 1.25, AQI 36/20 = 1.8, SGI 1200/1000 = 1.2, DEPI 28/20 = 1.4, SGAI 12/16 = 0.75,
    /// TATA (10 − 6)% × 1200 / 2000 = 0.024, LVGI 22/20 = 1.1.
    #[test]
    fn beneish_m_legs_and_neutral_fill() {
        let now = FundRow {
            filed: NaiveDate::from_ymd_opt(2025, 2, 15).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2024, 12, 31).unwrap(),
            revenue: Some(1200.0),
            gross_margin: Some(40.0),
            net_margin: Some(10.0),
            ocf_margin: Some(6.0),
            assets: Some(2000.0),
            rec_margin: Some(15.0),
            soft_assets: Some(36.0),
            dep_rate: Some(20.0),
            sga_margin: Some(12.0),
            lev: Some(22.0),
            sbc_margin: Some(3.0),
            gw_assets: Some(40.0),
            ..Default::default()
        };
        let prev = FundRow {
            filed: NaiveDate::from_ymd_opt(2024, 2, 15).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2023, 12, 31).unwrap(),
            revenue: Some(1000.0),
            gross_margin: Some(50.0),
            rec_margin: Some(10.0),
            soft_assets: Some(20.0),
            dep_rate: Some(28.0),
            sga_margin: Some(16.0),
            lev: Some(20.0),
            ..Default::default()
        };
        let near = |got: Option<f64>, want: f64| assert!((got.unwrap() - want).abs() < 1e-9, "{got:?} vs {want}");
        near(beneish_m(&now, &prev), -1.217804);
        // a missing leg reads 1.0: DSRI 1.5 -> 1 drops 0.92 × 0.5; a zero base does the same to LVGI 1.1
        near(beneish_m(&now, &FundRow { rec_margin: None, ..prev.clone() }), -1.677804);
        near(beneish_m(&now, &FundRow { lev: Some(0.0), ..prev.clone() }), -1.185104);
        // SGI and TATA are required, and `prev` must be an earlier fiscal year
        assert_eq!(beneish_m(&now, &FundRow { revenue: Some(0.0), ..prev.clone() }), None);
        assert_eq!(beneish_m(&FundRow { ocf_margin: None, ..now.clone() }, &prev), None);
        assert_eq!(beneish_m(&FundRow { assets: Some(0.0), ..now.clone() }, &prev), None);
        assert_eq!(beneish_m(&now, &FundRow { period_end: now.period_end, ..prev.clone() }), None);
        // fund_factors negates all three so high = clean, pairing the as-of row with the one a year back
        let f = fund_factors(&[prev.clone(), now.clone()], NaiveDate::from_ymd_opt(2025, 6, 30).unwrap(), 1);
        near(f.mscore, 1.217804);
        assert_eq!((f.sbc, f.goodwill), (Some(-3.0), Some(-40.0)));
    }

    /// (#413) SG&A 100/110/121 on revenue 1000, one fiscal year apart, at δ 0.15: 100 ÷ 0.25 = 400, then
    /// 0.85·400 + 110 = 450, then 0.85·450 + 121 = 503.5. A gap (no flow, or a skipped year) re-seeds from
    /// the newer run: 121 ÷ 0.25 = 484. EKP at δ 0.2 adds R&D 50 to the newest flow: 1000/3 -> 1130/3
    /// -> 1417/3, and book 500 (10% on 1000 at ROE 20) − goodwill 503.5 + 1417/3 is `int_book_ttm`.
    #[test]
    fn capital_stock_perpetual_inventory() {
        let row = |y: i32, sga: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 15).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            revenue: Some(1000.0),
            sga_margin: sga,
            ..Default::default()
        };
        let rows = [row(2021, Some(10.0)), row(2022, Some(11.0)), row(2023, Some(12.1))];
        let last = rows[2].filed;
        let k = |rows: &[FundRow], cutoff| capital_stock(rows, cutoff, 0.15, |r| Some(r.sga_margin? * r.revenue? / 100.0));
        let near = |got: Option<f64>, want: f64| assert!((got.unwrap() - want).abs() < 1e-9, "{got:?} vs {want}");
        near(k(&rows, last), 503.5); // filed ON the cutoff counts
        near(k(&rows, last - Duration::days(1)), 450.0); // the 2023 row is not filed yet
        near(k(&[rows[0].clone(), row(2022, None), rows[2].clone()], last), 484.0);
        near(k(&[rows[0].clone(), rows[2].clone()], last), 484.0); // 2022 missing: two years apart
        assert_eq!(k(&[rows[0].clone(), rows[1].clone(), row(2023, None)], last), None);
        // an old year restated after the cutoff stays out, though its period precedes the as-of row
        let late = FundRow { filed: NaiveDate::from_ymd_opt(2030, 1, 1).unwrap(), ..row(2020, Some(10.0)) };
        near(k(&[late, rows[0].clone(), rows[1].clone(), rows[2].clone()], last), 503.5);
        let now = FundRow {
            net_margin: Some(10.0),
            roe: Some(20.0),
            assets: Some(5035.0),
            gw_assets: Some(10.0),
            rnd_margin: Some(5.0),
            ..rows[2].clone()
        };
        let f = fund_factors(&[rows[0].clone(), rows[1].clone(), now.clone()], last, 1);
        near(f.org_cap, 10.0); // 503.5 of 5035
        near(f.int_book_ttm, 500.0 - 503.5 + 1417.0 / 3.0);
        assert_eq!(f.int_yield, None); // the backtest prices it
        let flat = FundRow { assets: Some(0.0), ..now.clone() };
        assert_eq!(fund_factors(&[rows[0].clone(), rows[1].clone(), flat], last, 1).org_cap, None);
        let no_gw = fund_factors(&[rows[0].clone(), rows[1].clone(), FundRow { gw_assets: None, ..now }], last, 1);
        near(no_gw.int_book_ttm, 500.0 + 1417.0 / 3.0);
    }

    /// (#505) 200..long_ma closes read signed vs the 200-session mean; outside that, None
    #[test]
    fn short_ma_pct_covers_only_the_young() {
        let flat = |n: usize, last: f64| -> Vec<f64> { (0..n).map(|i| if i + 1 == n { last } else { 100.0 }).collect() };
        let stock = crate::config::LONG_MA_SESSIONS;
        assert_eq!(short_ma_pct(&flat(199, 100.0), stock), None, "under 200 closes");
        assert_eq!(short_ma_pct(&flat(stock, 100.0), stock), None, "the 200-week one exists");
        let r = |x: Option<f64>| x.map(|v| (v * 100.0).round() / 100.0);
        assert_eq!(r(short_ma_pct(&flat(200, 299.0), stock)), Some(196.05), "mean 100.995: +196%");
        assert_eq!(r(short_ma_pct(&flat(500, 1.0), stock)), Some(-99.0), "below reads negative");
        // (#1040) a coin's 200 weeks are 1448 daily bars: 1200 closes still read the 200-day average
        let coin = per_cadence(stock, 365);
        assert_eq!(coin, 1448);
        assert_eq!(r(short_ma_pct(&flat(1200, 1.0), coin)), Some(-99.0), "a coin under its 200 weeks");
        assert_eq!(short_ma_pct(&flat(coin, 1.0), coin), None, "the coin's 200-week one exists");
    }

    /// (#522) FAIR's base is the median margin of the newest 3 fiscal years × this year's revenue, so a
    /// one-off year (LEN's 0.1%) can't sink it; the owner-earnings base takes SBC off each year first
    #[test]
    fn fair_base_is_the_three_year_median_margin() {
        let y = |yr: i32, fcf: f64, sbc: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(yr, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(yr - 1, 12, 31).unwrap(),
            fcf_margin: Some(fcf),
            sbc_margin: sbc,
            revenue: Some(200.0),
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let rows = [y(2022, 7.0, Some(2.0)), y(2023, 9.0, Some(2.0)), y(2024, 0.1, None)];
        let f = fund_factors(&rows, cutoff, 5);
        assert_eq!((f.fcf_ttm, f.fcf_base, f.oe_base), (Some(0.2), Some(14.0), Some(10.0)), "7% and 5% of 200");
        assert_eq!(fund_factors(&rows[2..], cutoff, 5).fcf_base, Some(0.2), "one year filed is its own base");
        // (#715) a leg reads its own line: FFO 10% of 100 five years back, 20% of 200 now = ×4 over 5 years
        let ffo = |yr: i32, m: f64, rev: f64| FundRow { ffo_margin: Some(m), net_margin: Some(m / 2.0), revenue: Some(rev), ..y(yr, 1.0, None) };
        let leg = |rows: &[FundRow]| {
            let f = fund_factors(rows, cutoff, 5);
            let r = |x: Option<f64>| x.map(|v| (v * 100.0).round() / 100.0);
            (f.ffo.base, r(f.ffo.cagr), f.ffo.short.map(|(g, s)| (r(Some(g)), r(Some(s)))), f.ni.base, f.sti)
        };
        let reit = [ffo(2019, 10.0, 100.0), ffo(2022, 30.0, 150.0), ffo(2023, 40.0, 150.0), ffo(2024, 20.0, 200.0)];
        assert_eq!(leg(&reit), (Some(60.0), Some(31.95), None, Some(30.0), None), "median 30% of 200; NI half of it");
        let burn = [ffo(2019, 10.0, 100.0), ffo(2024, 0.0, 200.0)];
        assert_eq!(leg(&burn).1, None, "zero FFO now is no rate");
        assert_eq!(leg(&reit[1..]).2, Some((Some(-5.72), Some(2.0))), "no row 5y back: 45 -> 40 over 2 years");
        let sti = FundRow { sti: Some(7.0), ..ffo(2024, 20.0, 200.0) };
        assert_eq!(leg(&[sti]).4, Some(7.0));
        let keys = |f: &FundFactors| serde_json::to_string(f).unwrap().contains("\"ffo\"");
        assert!(keys(&fund_factors(&reit, cutoff, 5)) && !keys(&FundFactors::default()), "an empty leg is not serialized");
        assert_eq!(median(vec![1.0, 3.0]), Some(2.0));
        assert_eq!(median(vec![]), None);
    }

    /// (#408) the as-of levels the backtest prices into FCF/EV and sales/EV: a 10% FCF margin on 200 of
    /// revenue is 20 of FCF. A missing leg is None; the yields stay None until the backtest fills them.
    #[test]
    fn fcf_and_revenue_levels_come_off_the_as_of_row() {
        let r = |fcf: Option<f64>, rev: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2023, 12, 31).unwrap(),
            fcf_margin: fcf,
            revenue: rev,
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let f = fund_factors(&[r(Some(10.0), Some(200.0))], cutoff, 5);
        assert_eq!((f.fcf_ttm, f.revenue_ttm), (Some(20.0), Some(200.0)));
        assert_eq!((f.fcf_ev_yield, f.sales_ev_yield, f.value_composite), (None, None, None));
        assert_eq!(fund_factors(&[r(None, Some(200.0))], cutoff, 5).fcf_ttm, None);
        assert_eq!(fund_factors(&[r(Some(10.0), None)], cutoff, 5).fcf_ttm, None);
        // (#484) FCF 20 now vs 10 five years back = +100% -> 14.9%/yr; a burn at either end -> None
        // (#676) the row 5y back is found by period end: 2023-12-31 less 1825 days is 2019-01-01
        let old = |fcf: f64| FundRow {
            filed: NaiveDate::from_ymd_opt(2019, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2018, 12, 31).unwrap(),
            ..r(Some(fcf), Some(100.0))
        };
        let g = |rows: &[FundRow]| fund_factors(rows, cutoff, 5).fcf_cagr.map(|g| (g * 10.0).round() / 10.0);
        assert_eq!(g(&[old(10.0), r(Some(10.0), Some(200.0))]), Some(14.9));
        assert_eq!(g(&[old(-10.0), r(Some(10.0), Some(200.0))]), None);
        assert_eq!(g(&[old(10.0), r(Some(-10.0), Some(200.0))]), None);
        assert_eq!(g(&[old(10.0), r(Some(0.0), Some(200.0))]), None, "zero FCF now is no rate");
        assert_eq!(g(&[r(Some(10.0), Some(200.0))]), None, "under 5 years filed");
        // (#498) the 5y-back row has no FCF figure: the oldest newer row >= 3y back stands in, over its span
        let at = |y: i32, fcf: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(y, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 1, 1).unwrap(),
            ..r(fcf, Some(100.0))
        };
        let now = FundRow { filed: NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(), period_end: NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(), ..r(Some(20.0), Some(100.0)) };
        let nvda = [at(2017, Some(1.0)), at(2019, None), at(2021, Some(10.0)), at(2022, Some(15.0)), now.clone()];
        assert_eq!(g(&nvda), Some(26.0), "2021 -> 2024, exactly 3y (1095 days): x2 over 3y");
        assert_eq!(g(&[at(2019, None), at(2022, Some(10.0)), now.clone()]), None, "2y is too short to stand in");
        assert_eq!(g(&[at(2019, Some(-5.0)), at(2021, Some(10.0)), now.clone()]), None, "a burn is a figure, no stand-in");
        let first_filing = FundRow { filed: NaiveDate::from_ymd_opt(2019, 1, 15).unwrap(), ..at(2019, Some(1.0)) };
        assert_eq!(g(&[first_filing, at(2019, None), now.clone()]), None, "the refiled year's own first filing never stands in");
        // (#505) no row 5y back at all: the oldest row 2+ years back, over its span; the scored rates stay None
        let short = |rows: &[FundRow]| {
            let f = fund_factors(rows, cutoff, 5);
            let r = |x: Option<(f64, f64)>| x.map(|(g, s)| ((g * 10.0).round() / 10.0, (s * 100.0).round() / 100.0));
            (f.rev_cagr, f.fcf_cagr, r(f.rev_cagr_short), r(f.fcf_cagr_short))
        };
        assert_eq!(short(&[at(2021, Some(10.0)), at(2022, Some(15.0)), now.clone()]), (None, None, Some((0.0, 3.0)), Some((26.0, 3.0))));
        assert_eq!(short(&[at(2022, Some(10.0)), now.clone()]).3, Some((41.5, 2.0)), "exactly 730 days stands in");
        // (#1065) 10 days short of whole years still counts: two 52-week years are 728 days, three 1092
        let back = |days, y| FundRow { period_end: now.period_end - Duration::days(days), ..at(y, Some(10.0)) };
        assert_eq!(short(&[back(728, 2022), now.clone()]).3.map(|(_, s)| s), Some(1.99), "two 52-week years");
        assert!(short(&[back(720, 2022), now.clone()]).3.is_some());
        assert_eq!(short(&[back(719, 2022), now.clone()]).3, None);
        assert!(g(&[at(2019, None), back(1085, 2021), now.clone()]).is_some(), "a stand-in 10 days short of 3y");
        assert_eq!(g(&[at(2019, None), back(1084, 2021), now.clone()]), None);
        assert_eq!(short(&[at(2023, Some(10.0)), now.clone()]).3, None, "1 year is too short");
        assert_eq!(short(&[at(2021, Some(-1.0)), now.clone()]).3, None, "a burn at the old end");
        assert_eq!(short(&nvda).2, None, "a row 5y back exists: the full rate's job, never the short one");
        // (#702) no rate CAN exist (the cells print "—"): under 2 years filed, or a base row at or below 0.
        // A base row with no figure is a tag gap and stays false (n/a).
        let dash = |rows: &[FundRow]| {
            let f = fund_factors(rows, cutoff, 5);
            (f.rev_dash, f.fcf_dash)
        };
        assert_eq!(dash(std::slice::from_ref(&now)), (true, true), "under 2 years filed");
        assert_eq!(dash(&[]), (false, false), "nothing filed yet is a gap");
        assert_eq!(dash(&[FundRow { filed: NaiveDate::from_ymd_opt(2030, 1, 1).unwrap(), ..now.clone() }]), (false, false), "filed after the cutoff");
        assert_eq!(dash(&[at(2023, Some(10.0)), now.clone()]), (true, true), "1 year is too short");
        assert_eq!(dash(&[at(2021, Some(10.0)), now.clone()]), (false, false), "a short rate exists");
        assert_eq!(dash(&[at(2021, Some(-1.0)), now.clone()]), (false, true), "a burn at the old end");
        assert_eq!(dash(&[FundRow { revenue: Some(0.0), ..at(2021, Some(10.0)) }, now.clone()]), (true, true), "a zero-revenue start");
        assert_eq!(dash(&[FundRow { revenue: None, ..at(2021, Some(10.0)) }, now.clone()]), (false, false), "no revenue line is a gap");
        assert_eq!(dash(&[old(-10.0), r(Some(10.0), Some(200.0))]), (false, true), "the 5y-back row burned");
        assert_eq!(dash(&[at(2019, None), now.clone()]), (false, false), "no FCF figure and no stand-in: a gap");
        assert_eq!(dash(&[at(2019, Some(1.0)), at(2021, Some(-1.0)), now.clone()]), (false, false), "the 5y row, not the oldest 2y, is the base");
        // FCF 20 over EV 2·40 + 20 = 100 -> 20%; a negative FCF drops out, never ranks last
        assert_eq!(ev_ebitda_yield(f.fcf_ttm, Some(2.0), Some(20.0), 40.0), Some(20.0));
        assert_eq!(ev_ebitda_yield(Some(-20.0), Some(2.0), Some(20.0), 40.0), None);
    }

    /// (#409) book equity from the two ratios sharing net income: a 10% net margin on 200 of revenue
    /// at a 20% ROE is 100 of book. ROE 0 is no book; a negative ROE on a profit is negative book, and
    /// `ev_ebitda_yield` with no net debt (EV = market cap) refuses it.
    #[test]
    fn book_level_comes_from_net_margin_over_roe() {
        let r = |roe: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2023, 12, 31).unwrap(),
            net_margin: Some(10.0),
            revenue: Some(200.0),
            roe,
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let f = fund_factors(&[r(Some(20.0))], cutoff, 5);
        assert_eq!(f.book_ttm, Some(100.0));
        assert_eq!((f.book_yield, f.mcap, f.small_pct), (None, None, None));
        assert_eq!(fund_factors(&[r(Some(0.0))], cutoff, 5).book_ttm, None);
        assert_eq!(fund_factors(&[r(None)], cutoff, 5).book_ttm, None);
        let neg = fund_factors(&[r(Some(-20.0))], cutoff, 5).book_ttm;
        assert_eq!(neg, Some(-100.0));
        assert_eq!(ev_ebitda_yield(neg, Some(2.0), None, 25.0), None);
        // book 100 over market cap 2·25 = 50 -> 200%
        assert_eq!(ev_ebitda_yield(f.book_ttm, Some(2.0), None, 25.0), Some(200.0));
    }

    /// (#410) R&D and net payout levels come off the as-of row like `fcf_ttm`: 5% and −2% of 200 are
    /// 10 and −4. `cap_yield` keeps the sign `ev_ebitda_yield` refuses, so a net issuer ranks last.
    #[test]
    fn rnd_and_payout_levels_and_signed_cap_yield() {
        let r = |rnd: Option<f64>, pay: Option<f64>| FundRow {
            filed: NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(2023, 12, 31).unwrap(),
            revenue: Some(200.0),
            rnd_margin: rnd,
            payout_margin: pay,
            ..Default::default()
        };
        let cutoff = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
        let f = fund_factors(&[r(Some(5.0), Some(-2.0))], cutoff, 5);
        assert_eq!((f.rnd_ttm, f.payout_ttm), (Some(10.0), Some(-4.0)));
        assert_eq!((f.rnd_yield, f.payout_yield), (None, None));
        let none = fund_factors(&[r(None, None)], cutoff, 5);
        assert_eq!((none.rnd_ttm, none.payout_ttm), (None, None));
        // −10 over a cap of 2·25 = 50 -> −20%
        assert_eq!(cap_yield(Some(-10.0), Some(2.0), 25.0), Some(-20.0));
        assert_eq!(cap_yield(Some(10.0), Some(2.0), 25.0), Some(20.0));
        assert_eq!(cap_yield(Some(0.0), Some(2.0), 25.0), Some(0.0));
        assert_eq!(cap_yield(Some(10.0), Some(0.0), 25.0), None);
        assert_eq!(cap_yield(Some(10.0), Some(2.0), 0.0), None);
        assert_eq!(cap_yield(None, Some(2.0), 25.0), None);
        assert_eq!(cap_yield(Some(10.0), None, 25.0), None);
    }

    /// (#407) `rev_stability`: revenue 100, 100, 150, 300 grows 0, 50, 100 -> sd 50 -> -50. A 2y gap
    /// (2019 -> 2021) is not a YoY pair and drops out; a zero revenue is no base; fewer than 3 growth
    /// values, a `yrs` window too short to hold 3, and rows filed after the cutoff are all None.
    #[test]
    fn rev_stability_is_negated_growth_dispersion() {
        let r = |y: i32, rev: f64| FundRow {
            filed: NaiveDate::from_ymd_opt(y + 1, 2, 1).unwrap(),
            period_end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
            revenue: Some(rev),
            ..Default::default()
        };
        let rows = [r(2016, 100.0), r(2017, 100.0), r(2018, 150.0), r(2019, 300.0), r(2021, 600.0)];
        let cutoff = NaiveDate::from_ymd_opt(2022, 6, 1).unwrap();
        assert_eq!(fund_factors(&rows, cutoff, 5).rev_stability, Some(-50.0));
        assert_eq!(fund_factors(&rows[..3], cutoff, 5).rev_stability, None); // 2 growth values
        assert_eq!(fund_factors(&rows, cutoff, 3).rev_stability, None); // last 4 rows: 50, 100, then the gap
        assert_eq!(fund_factors(&rows[..4], cutoff, 3).rev_stability, Some(-50.0)); // exactly 3 values fits yrs 3
        let before = NaiveDate::from_ymd_opt(2019, 6, 1).unwrap(); // 2016-2018 filed: 2 growth values
        assert_eq!(fund_factors(&rows, before, 5).rev_stability, None);
        let zero = [r(2016, 0.0), r(2017, 100.0), r(2018, 100.0), r(2019, 150.0), r(2020, 300.0)];
        assert_eq!(fund_factors(&zero, cutoff, 5).rev_stability, Some(-50.0)); // the 0 row is skipped, not divided by
    }

    /// `income_snapshot`: picks the newest COMPLETE year (1 = annual filing, 4+ = full quarterly year;
    /// 2-3 = partial, skipped), YoY vs the next-older row with report's exact math, and refuses to
    /// fabricate a number: no older row / zero prior EPS -> that component None; no complete year -> None.
    #[test]
    fn income_snapshot_complete_year_and_yoy() {
        let a = |year: i32, revenue: f64, eps: Option<f64>, quarters: usize| AnnualReport {
            year, revenue, gross_margin: None, op_margin: None, net_margin: Some(50.0), eps, shares: None,
            prior_eps: None, prior_shares: None, quarters, // no comparatives -> exercises the cross-filing FALLBACK
        };
        // shares-carrying variant for the buyback leg
        let s = |year: i32, revenue: f64, eps: Option<f64>, shares: Option<f64>, quarters: usize| AnnualReport {
            year, revenue, gross_margin: None, op_margin: None, net_margin: Some(50.0), eps, shares,
            prior_eps: None, prior_shares: None, quarters,
        };
        // newest year partial (3 quarters) -> skipped; snapshot = 2023 vs 2022
        let rows = vec![a(2024, 900.0, Some(9.0), 3), a(2023, 600.0, Some(6.0), 4), a(2022, 500.0, Some(4.0), 4)];
        let (rev, eps, net, bb) = income_snapshot(&rows).unwrap();
        assert!((rev.unwrap() - 20.0).abs() < 1e-9); // 600/500
        assert!((eps.unwrap() - 50.0).abs() < 1e-9); // 6/4
        assert_eq!(net, Some(50.0));
        assert_eq!(bb, None); // no shares on these rows
        // SEC-style annual filing (quarters == 1) counts as complete
        let sec = vec![a(2023, 600.0, Some(6.0), 1), a(2022, 500.0, Some(6.0), 1)];
        assert!((income_snapshot(&sec).unwrap().0.unwrap() - 20.0).abs() < 1e-9);
        // (#395) `newest_fy_idx` lands on the row the snapshot reads: partial years skipped, 4q or a 1-row filing kept
        assert_eq!(newest_fy_idx(&rows), Some(1));
        assert_eq!(newest_fy_idx(&[a(2024, 1.0, None, 2), a(2023, 1.0, None, 3), a(2022, 1.0, None, 1)]), Some(2));
        // buyback: shares shrank 100->95 -> −(−5%) = +5% (buying back); split-size jump -> None
        let buy = vec![s(2023, 600.0, Some(6.0), Some(95.0), 1), s(2022, 500.0, Some(6.0), Some(100.0), 1)];
        assert!((income_snapshot(&buy).unwrap().3.unwrap() - 5.0).abs() < 1e-9);
        let split = vec![s(2023, 600.0, Some(6.0), Some(200.0), 1), s(2022, 500.0, Some(6.0), Some(100.0), 1)];
        assert_eq!(income_snapshot(&split).unwrap().3, None); // +100% shares = split, not dilution signal
        // ...and the SAME jump now kills eps_yoy, which reads off the same un-split-adjusted rows.
        // MNST-shaped: 2:1 in early 2024, as-reported EPS 2.64 -> 1.49, which is -43.6% of pure artifact.
        let mnst = vec![s(2024, 700.0, Some(1.49), Some(200.0), 1), s(2023, 600.0, Some(2.64), Some(100.0), 1)];
        let snap = income_snapshot(&mnst).unwrap();
        assert_eq!(snap.1, None, "eps_yoy across a split is an artifact, not growth");
        assert_eq!(snap.3, None);
        assert!(snap.0.is_some(), "revenue has no share denominator -> a split can't touch it");
        // Below the 40% line it is ordinary dilution and BOTH legs survive: shares 100 -> 130 (+30%).
        let dilute = vec![s(2024, 700.0, Some(6.6), Some(130.0), 1), s(2023, 600.0, Some(6.0), Some(100.0), 1)];
        let d = income_snapshot(&dilute).unwrap();
        assert!((d.1.unwrap() - 10.0).abs() < 1e-9); // 6.6/6.0
        assert!((d.3.unwrap() + 30.0).abs() < 1e-9); // −(+30%) = issuance, not a buyback
        // No share data at all -> nothing to judge -> KEEP eps_yoy (absence of a signal isn't a verdict)
        let noshares = vec![a(2024, 700.0, Some(6.6), 1), a(2023, 600.0, Some(6.0), 1)];
        assert!((income_snapshot(&noshares).unwrap().1.unwrap() - 10.0).abs() < 1e-9);
        // SAME-FILING COMPARATIVES win over both the cross-filing read AND its guard. TPL FY2025, real
        // numbers: the row below it in the cache is 19.72 EPS / 23.02M shares (FY2024 as the FY2024 10-K
        // stated it, pre the second 3-for-1). Cross-filing that reads -64.7% EPS / +199.9% shares, which
        // the 40% rule then blanks -- the `n/a`s this work is about. The FY2025 filing's OWN comparatives
        // are 6.573 and 69,059,252, and they give the truth: +6.0% EPS, a 0.05% buyback.
        let tpl = vec![
            AnnualReport {
                year: 2025, revenue: 700.0, gross_margin: None, op_margin: None, net_margin: Some(50.0),
                eps: Some(6.97), shares: Some(69_027_492.0),
                prior_eps: Some(6.573), prior_shares: Some(69_059_252.0), quarters: 1,
            },
            s(2024, 600.0, Some(19.72), Some(23_019_751.0), 1),
        ];
        let t = income_snapshot(&tpl).unwrap();
        assert!((t.1.unwrap() - 6.04).abs() < 0.01, "eps_yoy {:?}", t.1);
        assert!((t.3.unwrap() - 0.046).abs() < 0.01, "buyback {:?}", t.3);
        // ...and dilution is NOT rescued by the same field -- COF-shaped, comparatives not restated.
        let cof = vec![
            AnnualReport {
                year: 2025, revenue: 700.0, gross_margin: None, op_margin: None, net_margin: Some(50.0),
                eps: Some(4.03), shares: Some(500.0), prior_eps: Some(11.59), prior_shares: Some(380.0),
                quarters: 1,
            },
            s(2024, 600.0, Some(11.59), Some(380.0), 1),
        ];
        let c = income_snapshot(&cof).unwrap();
        assert!((c.1.unwrap() + 65.23).abs() < 0.01, "real EPS collapse, not an artifact: {:?}", c.1);
        assert!((c.3.unwrap() + 31.58).abs() < 0.01, "issuance prints negative, no 40% blanking: {:?}", c.3);
        // oldest year in the data: nothing older to compare -> YoY components None, margin still real
        let lone = vec![a(2023, 600.0, Some(6.0), 4)];
        assert_eq!(income_snapshot(&lone).unwrap(), (None, None, Some(50.0), None));
        // zero prior EPS -> eps_yoy None (never a divide blow-up); prior zero revenue -> rev_yoy None
        let zeroes = vec![a(2023, 600.0, Some(6.0), 4), a(2022, 0.0, Some(0.0), 4)];
        assert_eq!(income_snapshot(&zeroes).unwrap(), (None, None, Some(50.0), None));
        // only partial years -> no snapshot at all
        assert_eq!(income_snapshot(&[a(2024, 900.0, None, 2)]), None);
        assert_eq!(income_snapshot(&[]), None);
    }

    /// (B) `annual_brief`: newest ≤5 complete years, partial years dropped, oldest→newest chain with
    /// rev/EPS CAGR; <2 complete years -> None; loss-year EPS endpoint -> EPS leg omitted, never a
    /// nonsense negative-ratio CAGR; EPS leg needs a verifiable share chain (present + no split jump).
    #[test]
    fn annual_brief_trajectory() {
        let y = |year: i32, revenue: f64, nm: Option<f64>, eps: Option<f64>, quarters: usize| AnnualReport {
            year, revenue, gross_margin: None, op_margin: None, net_margin: nm, eps, shares: Some(16.0e9),
            prior_eps: None, prior_shares: None, quarters,
        };
        // newest-first like annual_rollup; 2024 partial (2 quarters) must be dropped from the chain
        let rows = vec![
            y(2024, 100e9, Some(30.0), Some(9.9), 2),
            y(2023, 391e9, Some(25.0), Some(6.1), 1),
            y(2022, 383e9, Some(25.0), Some(6.1), 4),
            y(2021, 394e9, Some(25.0), Some(6.1), 1),
            y(2020, 366e9, Some(21.0), Some(3.3), 1),
            y(2019, 274e9, Some(21.0), Some(3.0), 1),
        ];
        let b = annual_brief(&rows).unwrap();
        assert!(b.starts_with("rev 5y 274.0B→366.0B→394.0B→383.0B→391.0B"), "{b}");
        assert!(b.contains("(+9%/yr)"), "{b}"); // (391/274)^(1/4)−1
        assert!(b.contains("net 21%→25%"), "{b}");
        assert!(b.contains("eps +19%/yr"), "{b}"); // (6.1/3.0)^(1/4)−1
        // one complete year -> no trajectory; loss endpoint -> EPS leg omitted, rev leg stays
        assert_eq!(annual_brief(&rows[..2]), None); // 2024 partial + 2023 = only 1 complete
        let loss = vec![y(2023, 600.0, None, Some(2.0), 1), y(2022, 500.0, None, Some(-1.0), 1)];
        let lb = annual_brief(&loss).unwrap();
        assert!(!lb.contains("eps"), "{lb}");
        assert!(lb.contains("rev 2y 500→600 (+20%/yr)"), "{lb}");
        // a >40% share-count jump (split) makes as-reported EPS CAGR a lie -> leg omitted
        let ys = |year: i32, eps: f64, shares: f64| AnnualReport {
            year, revenue: 500.0, gross_margin: None, op_margin: None, net_margin: None,
            eps: Some(eps), shares: Some(shares), prior_eps: None, prior_shares: None, quarters: 1,
        };
        let split = vec![ys(2023, 2.0, 1000.0), ys(2022, 15.0, 100.0)];
        assert!(!annual_brief(&split).unwrap().contains("eps"));
        let nosplit = vec![ys(2023, 18.0, 102.0), ys(2022, 15.0, 100.0)];
        assert!(annual_brief(&nosplit).unwrap().contains("eps +20%/yr"));
        // (GOOG shape) a missing share count anywhere in the window = UNVERIFIABLE split history ->
        // leg omitted even with profitable endpoints (Alphabet's pre-2022 counts are per-class only,
        // so the 2022 20:1 split was invisible and eps -44%/yr printed against rev +12%/yr).
        let noshares = AnnualReport {
            year: 2021, revenue: 257.6e9, gross_margin: None, op_margin: None, net_margin: None,
            eps: Some(112.2), shares: None, prior_eps: None, prior_shares: None, quarters: 1,
        };
        let unverifiable = vec![ys(2025, 10.81, 12.2e9), noshares];
        let ub = annual_brief(&unverifiable).unwrap();
        assert!(!ub.contains("eps"), "{ub}");
    }

    /// (#344) Census survivors across `core.rs`'s small helpers. Each input sits EXACTLY on the line
    /// the original and its mutant disagree about — a zero close, a zero base, a window the history
    /// covers to the day — because an input clear of the line grades nothing.
    #[test]
    fn census_344_small_helpers_hold_their_boundaries() {
        let d = |y: i32, m: u32, day: u32| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        // a zero close is DROPPED before pairing, never paired: it would read -100% and then +inf
        assert_eq!(
            monthly_returns_tail(&[d(2024, 1, 15), d(2024, 2, 15), d(2024, 3, 15)], &[100.0, 0.0, 110.0], 12),
            monthly_returns_tail(&[d(2024, 1, 15), d(2024, 3, 15)], &[100.0, 110.0], 12)
        );
        // the cap window STARTS on a bar dated exactly `last - max_years` (at/after, not after)
        let last = d(2024, 1, 1);
        let dates = [last - Duration::days(3000), last - Duration::days(1826), last];
        let capped = capped_life_cagr(&dates, &[100.0, 100.0, 200.0], 5.0);
        assert!(capped.is_some() && capped == life_cagr(&dates[1..], &[100.0, 200.0]), "{capped:?}");
        // a zero close is not a bar, and two real closes are enough to measure
        assert_eq!(longest_underwater_yrs(&[100.0, 0.0, 90.0], 1), longest_underwater_yrs(&[100.0, 90.0], 1));
        assert!(longest_underwater_yrs(&[100.0, 90.0], 1).is_some());
        // zero is not negative, the sign survives, and a 3-digit number takes no separator
        assert_eq!(fmt_money2(0.0), "0.00");
        assert_eq!(fmt_money2(-1234.5), "-1,234.50");
        assert_eq!(fmt_money2(100.0), "100.00");
        assert_eq!(price_pct_rank(&[100.0, 110.0]), 100.0, "two closes are a history");
        // every NUPL band boundary belongs to the band ABOVE it
        for (x, zone) in [(0.0, "Hope/Fear"), (0.25, "Optimism/Anxiety"), (0.3, "Optimism/Anxiety"), (0.5, "Belief/Denial"), (0.75, "Euphoria/Greed")] {
            assert_eq!(nupl_zone(x), zone, "NUPL {x}");
        }
        assert_eq!(sector_symbol("AAPL,Apple Inc., ", &[]), Some(("AAPL".to_string(), "other".to_string())), "a blank sector cell is no sector");
        let blank = r#"<table id="constituents"><tr><th>Symbol</th></tr><tr><td></td><td>X</td><td>Materials</td></tr></table>"#;
        assert!(wiki_constituents(blank, &[]).is_empty(), "a row with no symbol is malformed, whatever its sector");
        assert_eq!(hold_aum_floor_label(1e9), "1");
        assert_eq!(hold_aum_floor_label(5e8), "0.5");
        assert_eq!(hold_aum_floor_label(1e10), "10");
        assert_eq!(hold_aum_floor_label(9e7), "0.09", "(#1022) the sector floor is not €0.1B");
        assert_eq!(hold_aum_floor_label(4.99e8), "0.499", "(#1022) €1M under 5e8 is not 0.5");
        let rec = "<FinInstrmGnlAttrbts><Id>IE00BJ0KDQ92</Id><FullNm>Xtrackers MSCI World ETF 1C</FullNm><ClssfctnTp>CEOGMS</ClssfctnTp></FinInstrmGnlAttrbts>";
        assert_eq!(firds_etf_isins(rec), vec!["IE00BJ0KDQ92".to_string()], "an ETF token alone is enough");
        let bls = |prior: &str| serde_json::json!({"Results": {"series": [{"data": [
            {"year": "2023", "period": "M12", "value": "300.0"},
            {"year": "2022", "period": "M12", "value": prior},
        ]}]}});
        assert!(parse_bls_cpi(&bls("250.0")).get(&2023).is_some_and(|v| (v - 20.0).abs() < 1e-9));
        assert!(parse_bls_cpi(&bls("0")).is_empty(), "a zero base is no base");
        // a perfect-shape twin 2.94% short on cumulative return: inside the 3% bar. Any other way of
        // compounding the months (divide, multiply the moves, subtract them, skip the /100) lands it
        // outside, so this one pair grades the whole `cum` closure.
        let own: Vec<f64> = (0..24).map(|k| if k % 3 == 0 { 4.0 } else { -1.0 }).collect();
        let donor: Vec<f64> = own.iter().map(|r| r - 0.125).collect();
        assert!(proxy_corr(&own, &donor).is_some(), "a 2.94% gap is a twin");
        // horizon_changes: only legs >= 1Y deflate, by exactly the years the leg spans
        let last = d(2025, 6, 30);
        let days: Vec<NaiveDate> = (0..400).rev().map(|k| last - Duration::days(k)).collect();
        let px: Vec<f64> = (0..400).map(|k| 100.0 + k as f64 * 0.1).collect();
        let none = BTreeMap::new();
        let infl: BTreeMap<i32, f64> = [(2025, 10.0)].into_iter().collect();
        let at = |v: &[Option<(String, f64)>], l: &str| v[HORIZONS.iter().position(|(h, _)| *h == l).unwrap()].as_ref().map(|(_, p)| *p);
        let nominal = horizon_changes(&days, &px, None, &none, None);
        let real = horizon_changes(&days, &px, None, &none, Some(&infl));
        assert_eq!(at(&real, "1M"), at(&nominal, "1M"), "short legs are never deflated");
        let (n1y, r1y) = (at(&nominal, "1Y").unwrap(), at(&real, "1Y").unwrap());
        assert!((r1y - real_pct(n1y, 10.0)).abs() < 1e-9 && r1y < n1y, "1Y deflates by ONE year: {n1y} -> {r1y}");
        // a record starting exactly 31 days after the 1Y anchor still reaches it: the slack is inclusive
        let short: Vec<NaiveDate> = (0..=334).rev().map(|k| last - Duration::days(k)).collect();
        let sp: Vec<f64> = (0..=334).map(|k| 100.0 + k as f64 * 0.1).collect();
        assert!(at(&horizon_changes(&short, &sp, None, &none, None), "1Y").is_some());
        let cutoff = d(2024, 6, 1);
        let buy = |back: i64| InsiderTx { date: cutoff - Duration::days(back), buy: true };
        assert_eq!(insider_net_buys(&[buy(10), buy(5)], cutoff, 90), Some(2.0));
        assert_eq!(convert_price(100.0, "USD", "EUR", Some(0.9), Some(0.0)), None, "a zero rate is an unknown rate");
        assert!(convert_price(100.0, "USD", "GBP", Some(0.9), Some(1.2)).is_some_and(|p| (p - 75.0).abs() < 1e-9));
        assert_eq!(convert_price(100.0, "USD", "EUR", Some(0.0), Some(1.0)), None, "so is a zero SOURCE rate");
        assert_eq!(quality_return(Some(20.0), Some(0.0), None), Some(20.0), "a zero ROA judges nothing");
        assert_eq!(peg_yield(Some(0.0), Some(10.0), 100.0), None, "zero earnings is not cheap");
        assert_eq!(peg_yield_from_pe(0.0, Some(10.0)), None);
        assert_eq!(yoy_pct(Some(5.0), Some(0.0)), None);
        assert_eq!(yoy_pct(Some(-1.0), Some(-2.0)), Some(50.0), "(#602) a loss halving is growth, not a collapse");
        assert_eq!(yoy_pct(Some(-3.0), Some(-1.0)), Some(-200.0), "and a loss tripling is a fall");
        assert_eq!(yoy_pct(Some(1.0), Some(-1.0)), Some(200.0), "a turn to profit");
        let f = FundFactors { gross_margin: Some(3.0), op_margin: Some(4.0), ..Default::default() };
        assert_eq!(select_fund_factor(&f, "gross_margin"), Some(3.0));
        assert_eq!(select_fund_factor(&f, "op_margin"), Some(4.0));
        // shares is a LEVEL: two same-year rows MEAN, never sum
        let q = |m: u32| FundRow { filed: d(2024, m, 1), period_end: d(2023, m, 28), shares: Some(100.0), ..Default::default() };
        assert_eq!(annual_rollup(&[q(3), q(6)])[0].shares, Some(100.0));
        let ar = |year: i32, shares: f64| AnnualReport {
            year, revenue: 100.0, gross_margin: None, op_margin: None, net_margin: None, eps: None,
            shares: Some(shares), prior_eps: None, prior_shares: None, quarters: 1,
        };
        assert_eq!(income_snapshot(&[ar(2024, -90.0), ar(2023, -100.0)]).unwrap().3, None, "a negative base is no base");
        let span = [d(2020, 1, 1), d(2021, 1, 1)];
        assert_eq!(dividends_in_window(&[(d(2020, 6, 1), 1.5)], &span, 366), Some(1.5), "a window covered to the day is covered");
        assert_eq!(dividend_yields(&[Some(1.0)], Some(0.0))[0], None, "no price, no yield");
        assert_eq!(dividend_yields(&[Some(2.0)], Some(100.0))[0], Some(2.0));
        // 1Y divides by exactly 1.0 year, where `/` and `*` agree; 5Y is where the annualising shows
        let y5 = dividend_yields(&[None, Some(5.0)], Some(100.0))[1];
        assert!(y5.is_some_and(|y| (y - 1.0).abs() < 1e-12), "5.0 paid over 5 years on 100 is 1%/yr: {y5:?}");
        assert_eq!(pct_cell(Some(&(String::new(), 1500.0))), "+1500%");
        // the lifted splice-trim gate: knob AND not-a-coin
        assert!(pit_splice_trim(true, "AAPL"));
        assert!(!pit_splice_trim(true, "BTC-EUR"));
        assert!(!pit_splice_trim(false, "AAPL"));
    }

    /// (#344) `fund_factors` carried 32 census survivors, the largest cluster in the file. The main
    /// fixture lands every factor on a hand-checkable number; each guard, split and window case after
    /// it puts ONE input on the line its mutant moves.
    #[test]
    fn census_344_fund_factors_on_the_line() {
        let d = |y: i32, m: u32, day: u32| NaiveDate::from_ymd_opt(y, m, day).unwrap();
        let cutoff = d(2024, 6, 1); // -365d = 2023-06-02, -730d = 2022-06-02, -1095d = 2021-06-02
        let row = |filed: NaiveDate, pe: NaiveDate| FundRow { filed, period_end: pe, ..Default::default() };
        let r0 = FundRow { revenue: Some(100.0), op_margin: Some(8.0), net_margin: Some(5.0), eps: Some(2.0), ..row(d(2022, 3, 1), d(2021, 12, 31)) };
        let r1 = FundRow {
            revenue: Some(144.0), op_margin: Some(12.0), net_margin: Some(7.0), eps: Some(2.5), prior_eps: Some(2.0), shares: Some(100.0),
            ..row(d(2023, 3, 1), d(2022, 12, 31))
        };
        let r2 = FundRow {
            revenue: Some(180.0), op_margin: Some(15.0), net_margin: Some(6.0), eps: Some(3.0), prior_eps: Some(2.5), shares: Some(90.0),
            ..row(d(2024, 3, 1), d(2023, 12, 31))
        };
        // filed AFTER the cutoff: a tenfold EPS step that must never reach the chain
        let late = FundRow { eps: Some(10.0), prior_eps: Some(1.0), ..row(d(2024, 9, 1), d(2024, 6, 30)) };
        let f = fund_factors(&[r0, r1, r2, late], cutoff, 2);
        let near = |v: Option<f64>, want: f64| v.is_some_and(|v| (v - want).abs() < 1e-9);
        assert!(near(f.rev_accel, 25.0 - (1.8f64.sqrt() - 1.0) * 100.0), "1Y +25% less the 2Y CAGR: {:?}", f.rev_accel);
        assert!(near(f.margin_trend, 3.0), "{:?}", f.margin_trend);
        assert!(near(f.eps_growth, (1.5f64.sqrt() - 1.0) * 100.0), "chained 1.2 x 1.25: {:?}", f.eps_growth);
        assert!(near(f.buyback_yield, 10.0), "100 -> 90 shares is a 10% buyback: {:?}", f.buyback_yield);
        assert!(near(f.margin_stability, -1.0), "sd of 5, 7, 6: {:?}", f.margin_stability);

        // a three-row chain: C0 (no comparative), A (step 2.0), B (the step under test)
        let c0 = |eps: f64| FundRow { eps: Some(eps), ..row(d(2022, 3, 1), d(2021, 12, 31)) };
        let a = |shares: Option<f64>| FundRow { eps: Some(2.0), prior_eps: Some(1.0), shares, ..row(d(2023, 3, 1), d(2022, 12, 31)) };
        let b = |e: f64, p: Option<f64>, shares: Option<f64>| FundRow { eps: Some(e), prior_eps: p, shares, ..row(d(2024, 3, 1), d(2023, 12, 31)) };
        let eg = |rows: &[FundRow]| fund_factors(rows, cutoff, 2).eps_growth;
        let endpoint = Some(cagr((3.0 / 2.0 - 1.0) * 100.0, 2.0)); // B's 3.0 over C0's 2.0
        // a zero comparative breaks the chain, and the endpoint read takes over
        assert_eq!(eg(&[c0(2.0), a(None), b(3.0, Some(0.0), None)]), endpoint);
        // a zero or a loss EPS breaks the chain AND fails the endpoint's own positivity test
        assert_eq!(eg(&[c0(2.0), a(None), b(0.0, Some(2.0), None)]), None);
        assert_eq!(eg(&[c0(2.0), a(None), b(-1.0, Some(2.0), None)]), None);
        // no comparative, over a zero-EPS base: the endpoint has no base either
        assert_eq!(eg(&[c0(0.0), a(None), b(3.0, None, None)]), None);
        // the split guard: a zero share base guards nothing, and a step of EXACTLY 40% is not a split
        assert_eq!(eg(&[c0(2.0), a(Some(0.0)), b(3.0, None, Some(100.0))]), endpoint);
        assert_eq!(eg(&[c0(2.0), a(Some(100.0)), b(3.0, None, Some(60.0))]), endpoint);
        // the chain's window is (cutoff - (yrs+1)y, cutoff]: a row ON the far edge is out, one inside is in.
        // (#676) The endpoint read finds its 2y-back row by period end (B's 2023-12-31 less 730 days is
        // 2021-12-31), so ONE row serves both: at 2024-06-01 it is inside the window, and at 2024-12-30
        // (2021-12-31 + 1095 days) it sits on the far edge and is also the endpoint's base.
        let early = FundRow { eps: Some(2.5), prior_eps: Some(2.0), ..row(d(2022, 3, 1), d(2021, 12, 31)) };
        let on_edge = fund_factors(&[early.clone(), b(3.0, Some(2.5), None)], d(2024, 12, 30), 2).eps_growth;
        assert_eq!(on_edge, Some(cagr((3.0 / 2.5 - 1.0) * 100.0, 2.0)), "edge row out -> endpoint");
        assert_eq!(eg(&[early, b(3.0, Some(2.5), None)]), Some(cagr((1.2 * 1.25 - 1.0) * 100.0, 2.0)), "inside -> chained");
        // buyback's cross-filing fallback: a negative share base is no base
        let sh = |filed: NaiveDate, pe: NaiveDate, n: f64| FundRow { shares: Some(n), ..row(filed, pe) };
        let neg = [sh(d(2023, 3, 1), d(2022, 12, 31), -100.0), sh(d(2024, 3, 1), d(2023, 12, 31), -90.0)];
        assert_eq!(fund_factors(&neg, cutoff, 2).buyback_yield, None);
    }

    /// (#344) `annual_brief`'s 28 survivors. A chained EPS leg of exactly +10%/yr pins the arithmetic;
    /// each variant after it breaks ONE leg on its own boundary, and none of them may print an EPS figure.
    #[test]
    fn census_344_annual_brief_legs_on_the_line() {
        let y = |year: i32, revenue: f64, eps: f64, prior: Option<f64>, shares: Option<f64>| AnnualReport {
            year, revenue, gross_margin: None, op_margin: None, net_margin: None, eps: Some(eps),
            shares, prior_eps: prior, prior_shares: None, quarters: 1,
        };
        let chain = |e: f64, p: f64| {
            vec![y(2023, 300.0, e, Some(p), None), y(2022, 200.0, 2.42, Some(2.0), None), y(2021, 100.0, 1.0, None, None)]
        };
        let b = annual_brief(&chain(3.0, 3.0)).unwrap();
        assert!(b.contains(" · eps +10%/yr"), "1.21 x 1.00 over two steps: {b}");
        for (e, p) in [(-1.0, 3.0), (0.0, 3.0), (3.0, 0.0)] {
            let b = annual_brief(&chain(e, p)).unwrap();
            assert!(!b.contains("eps"), "step {e}/{p} breaks the chain, and no shares means no fallback: {b}");
        }
        // the endpoint fallback (no comparatives): live, and blank at a zero EPS on either end
        let flat = |first: f64, last: f64| vec![y(2023, 300.0, last, None, Some(100.0)), y(2022, 200.0, first, None, Some(100.0))];
        assert!(annual_brief(&flat(1.0, 2.0)).unwrap().contains(" · eps +100%/yr"));
        assert!(!annual_brief(&flat(0.0, 2.0)).unwrap().contains("eps"));
        assert!(!annual_brief(&flat(1.0, 0.0)).unwrap().contains("eps"));
        // a negative share count verifies nothing
        let neg = vec![y(2023, 300.0, 18.0, None, Some(-102.0)), y(2022, 200.0, 15.0, None, Some(-100.0))];
        assert!(!annual_brief(&neg).unwrap().contains("eps"));
        // the revenue CAGR needs a positive revenue at BOTH ends
        for (first, last) in [(0.0, 300.0), (200.0, 0.0)] {
            let r = vec![y(2023, last, 2.0, None, None), y(2022, first, 1.0, None, None)];
            assert!(!annual_brief(&r).unwrap().contains("%/yr)"), "revenue {first} -> {last}");
        }
    }

    /// (#344) The (#99) total-return leg sums the dividends paid BY the cutoff bar, and no later one.
    #[test]
    fn census_344_backtest_quote_tr_cagr_stops_at_the_cutoff() {
        let dates: Vec<NaiveDate> = (0..72i32).map(|m| NaiveDate::from_ymd_opt(2010 + m / 12, (m % 12) as u32 + 1, 15).unwrap()).collect();
        let closes: Vec<f64> = (0..72).map(|m| 100.0 + m as f64).collect();
        let as_of = 59; // 2014-12-15
        let divs = [(NaiveDate::from_ymd_opt(2012, 6, 15).unwrap(), 1.0), (NaiveDate::from_ymd_opt(2015, 6, 15).unwrap(), 50.0)];
        let q = backtest_quote("X", &dates, &closes, &divs, as_of, 12, &BTreeMap::new());
        assert!(q.tr_cagr.is_some());
        assert_eq!(q.tr_cagr, tr_life_cagr(&dates[..=as_of], &closes[..=as_of], 1.0), "the 2015 payout is after the cutoff");
    }

    /// (Item 4) `insider_net_buys` counts P(+1)/S(−1) only in [cutoff−window, cutoff): a same-day or later
    /// filing is excluded (look-ahead guard), and an empty window -> None (no coverage, never a fake 0).
    #[test]
    fn insider_net_buys_windows_and_guards() {
        let d = |m, day| NaiveDate::from_ymd_opt(2020, m, day).unwrap();
        let txns = vec![
            InsiderTx { date: d(1, 10), buy: true },  // in window for a Mar cutoff
            InsiderTx { date: d(2, 15), buy: true },  // in window
            InsiderTx { date: d(2, 20), buy: false }, // in window (a sale, −1)
            InsiderTx { date: d(3, 1), buy: true },   // ON the cutoff -> excluded (look-ahead)
        ];
        let cutoff = d(3, 1);
        assert_eq!(insider_net_buys(&txns, cutoff, 90), Some(1.0)); // +1 +1 −1 = +1; the d(3,1) buy excluded
        assert_eq!(insider_net_buys(&txns, cutoff, 5), None); // nothing in the 5d before -> no coverage
        assert_eq!(insider_net_buys(&[], cutoff, 90), None); // no data -> None
        // (#448) the same window split into (buys, sales); the window's first day counts, the cutoff doesn't
        assert_eq!(insider_counts(&txns, cutoff, 90), (2, 1));
        assert_eq!(insider_counts(&txns, cutoff, 10), (0, 1)); // 2020 is leap: Mar 1 − 10 = Feb 20, the sale
        assert_eq!(insider_counts(&[], cutoff, 90), (0, 0));
    }

    /// (#1301) The newest row strictly before the cutoff is the holding; a row on the cutoff is unread, a
    /// split after the row multiplies it onto the chart basis, and every guard reads None.
    #[test]
    fn insider_own_pct_reads_the_last_row_before_the_cutoff() {
        let d = |m, day| NaiveDate::from_ymd_opt(2020, m, day).unwrap();
        let rows = [(d(1, 31), 10.0), (d(2, 29), 20.0), (d(3, 31), 40.0)];
        let sh = Some(1000.0);
        assert_eq!(insider_own_pct(&rows, &[], d(3, 31), sh), Some(2.0)); // the Mar 31 row sits ON the cutoff
        assert_eq!(insider_own_pct(&rows, &[], d(4, 1), sh), Some(4.0));
        assert_eq!(insider_own_pct(&rows, &[], d(1, 31), sh), None); // nothing before the first row
        assert_eq!(insider_own_pct(&[], &[], d(4, 1), sh), None);
        assert_eq!(insider_own_pct(&rows, &[], d(4, 1), None), None);
        assert_eq!(insider_own_pct(&rows, &[], d(4, 1), Some(0.0)), None);
        assert_eq!(insider_own_pct(&rows, &[], d(4, 1), Some(-1000.0)), None);
        assert_eq!(insider_own_pct(&[(d(1, 31), 0.0)], &[], d(4, 1), sh), None); // no stake is no reading
        assert_eq!(insider_own_pct(&[(d(1, 31), 1000.0)], &[], d(4, 1), sh), Some(100.0)); // exactly all kept
        assert_eq!(insider_own_pct(&[(d(1, 31), 1001.0)], &[], d(4, 1), sh), None);
        // a 2:1 split after the Feb row doubles it; one on the row's own day is already in its count
        assert_eq!(insider_own_pct(&rows, &[(d(3, 10), 2.0)], d(3, 31), sh), Some(4.0));
        assert_eq!(insider_own_pct(&rows, &[(d(2, 29), 2.0)], d(3, 31), sh), Some(2.0));
    }

    /// (#518) Newest change per manager inside [cutoff-135d, cutoff): the cutoff day and older changes are
    /// out, a newer trim cancels an older add, a same-day tie keeps the first listed, and only manager 0
    /// marks Berkshire. (#614) A holding record sets `brk_held` alone, never an adder.
    #[test]
    fn holder_flags_counts_each_managers_newest_change() {
        let d = |s: &str| s.parse::<NaiveDate>().expect("date");
        let tx = |filed: &str, manager, add| HolderTx { filed: d(filed), manager, add };
        let cutoff = d("2020-06-01");
        let txs = vec![
            tx("2020-01-18", 1, true),  // 2020-06-01 - 135d = 2020-01-18: the window's first day counts
            tx("2020-01-17", 2, true),  // a day older: out
            tx("2020-02-14", 3, true),  // adder...
            tx("2020-05-15", 3, false), // ...whose newer trim replaces the add
            tx("2020-05-15", 4, true),  // same-day tie, first listed stands: add
            tx("2020-05-15", 4, false),
            tx("2020-05-14", 5, true),
            tx("2020-06-01", 6, true),  // on the cutoff: out
            tx("2020-05-20", HOLDER_BRK, true),
            tx("2020-02-14", HOLDER_BRK_HELD, true), // an older quarter's holding
        ];
        assert_eq!(holder_flags(&txs, cutoff), HolderFlags { brk_add: true, brk_held: true, adders: 4, net: 3 });
        // Berkshire's newest change a sale: no brk_add, and the net drops by two; gone from the newer quarter
        let mut sold = txs.clone();
        sold.push(tx("2020-05-25", HOLDER_BRK, false));
        sold.push(tx("2020-05-15", HOLDER_BRK_HELD, false));
        assert_eq!(holder_flags(&sold, cutoff), HolderFlags { brk_add: false, brk_held: false, adders: 3, net: 1 });
        // a cutoff before every filing reads all zero
        assert_eq!(holder_flags(&txs, d("2019-01-01")), HolderFlags::default());
    }

    /// (#559) The FEC and SEC spellings of one firm reduce to the same key; the PAC words end it.
    #[test]
    fn pac_name_key_matches_fec_and_sec_spellings() {
        let k = pac_name_key;
        assert_eq!(k("Apple Inc. /CA/"), "APPLE");
        assert_eq!(k("PROCTER & GAMBLE COMPANY, THE"), "PROCTER GAMBLE");
        assert_eq!(k("Procter and Gamble Co"), "PROCTER GAMBLE");
        assert_eq!(k("MCDONALD'S CORPORATION (MCDONALD'S)"), "MCDONALDS");
        assert_eq!(k("ACME (DE) WIDGETS INC"), "ACME WIDGETS", "a mid-name parenthetical closes");
        assert_eq!(k("AMAZON.COM, INC."), "AMAZONCOM");
        assert_eq!(k("BEAZER HOMES USA INC POLITICAL ACTION COMMITT"), "BEAZER HOMES USA");
        assert_eq!(k("ELI LILLY AND COMPANY EMPLOYEES PAC"), "ELI LILLY");
        assert_eq!(k("GOLDMAN SACHS GROUP INC"), "GOLDMAN SACHS");
        assert_eq!(k("PAC"), "");
    }

    /// (#559) Breadth = distinct candidates with a net positive sum, pooled over a firm's PACs: memo rows,
    /// non-24K rows, refunds and non-corporate committees all fall out; a giftless corporate PAC reads 0.
    #[test]
    fn pac_cycle_breadth_counts_net_positive_candidates() {
        // cm: [0] id, [1] name, [12] ORG_TP, [13] connected org; 15 fields
        let cm_row = |id: &str, name: &str, tp: &str, org: &str| {
            format!("{id}|{name}|||||||||||{tp}|{org}|")
        };
        let cm = [
            cm_row("C1", "ACME PAC", "C", "ACME CORP"),
            cm_row("C2", "ACME EMPLOYEES FUND", "C", "Acme Corporation"), // same firm, second PAC
            cm_row("C3", "WIDGET INC POLITICAL ACTION COMMITTEE", "C", ""), // blank org: committee name
            cm_row("C4", "TEACHERS PAC", "L", "TEACHERS UNION"),          // labour: not a corporation
            "C5|SHORT PAC|||||||||||C|SHORT CO".to_string(),             // 14 fields: just long enough
        ]
        .join("\n");
        // pas2: [0] committee, [5] type, [14] amount, [16] candidate, [19] memo; 22 fields
        let gift = |id: &str, tp: &str, amt: &str, cand: &str, memo: &str| {
            let mut f = [""; 22];
            (f[0], f[5], f[14], f[16], f[19]) = (id, tp, amt, cand, memo);
            f.join("|")
        };
        let pas2 = [
            gift("C1", "24K", "1000", "H1", ""),
            gift("C2", "24K", "500", "H1", ""),  // same candidate via the other PAC: still one
            gift("C1", "24K", "1000", "H2", ""),
            gift("C2", "24K", "-1000", "H2", ""), // refunded in full: net 0, out
            gift("C1", "24K", "800", "H3", "X"),  // memo: out
            gift("C1", "24E", "800", "H4", ""),   // independent expenditure: out
            gift("C4", "24K", "900", "H5", ""),   // labour PAC: out
            gift("C1", "24K", "250.50", "S6", ""),
            ["C5", "", "", "", "", "24K", "", "", "", "", "", "", "", "", "100", "", "H7", "", "", ""].join("|"), // 20 fields
        ]
        .join("\n");
        let b = pac_cycle_breadth(&cm, &pas2);
        assert_eq!(b.get("ACME"), Some(&("ACME CORP".to_string(), 2))); // H1 + S6
        assert_eq!(b.get("WIDGET"), Some(&("WIDGET INC POLITICAL ACTION COMMITTEE".to_string(), 0)));
        assert_eq!(b.get("SHORT"), Some(&("SHORT CO".to_string(), 1)));
        assert_eq!(b.len(), 3);
    }

    /// (#559) A cutoff reads the newest cycle that ended [`PAC_LAG_DAYS`] before it.
    #[test]
    fn pac_cycle_waits_out_the_filing_lag() {
        let d = |s: &str| s.parse::<NaiveDate>().expect("date");
        assert_eq!(pac_cycle(d("2005-03-31")), 2004); // 90 days back is 2004-12-31: the cycle has ended
        assert_eq!(pac_cycle(d("2005-03-30")), 2002);
        assert_eq!(pac_cycle(d("2006-12-31")), 2004); // odd and even years both floor to the even year
        assert_eq!(pac_cycle(d("2008-01-01")), 2006);
    }

    /// (PIT) The membership parser and its HALF-OPEN boundary. The boundary is the entire correctness
    /// claim of the small source file — `sp500_spans`' doc records that reading `end` as INCLUSIVE
    /// mis-rebuilds 604 of the publisher's 2718 snapshots — and that measurement lives in a comment,
    /// which nothing enforces. This is the executable half. The malformed rows are here for the same
    /// reason: the dangerous parse failure is not a dropped row, it is a garbled `end_date` quietly
    /// becoming `None` and readmitting a dead ticker to today's index.
    #[test]
    fn sp500_spans_parse_and_the_half_open_boundary() {
        let d = |s: &str| s.parse::<NaiveDate>().expect("date");
        let csv = "ticker,start_date,end_date\n\
                   AAPL,1996-01-02,\n\
                   BF.B,1996-01-02,\n\
                   AAL,1996-01-02,2013-12-09\n\
                   AAL,2015-03-23,\n\
                   SBNY,2015-08-05,2023-03-15\n\
                   ,2000-01-01,\n\
                   JUNK,not-a-date,\n\
                   BAD,2000-01-01,also-not-a-date\n";
        let spans = sp500_spans(csv);

        // Yahoo form on the way IN, so the caller looks a name up with the same string it fetches.
        assert!(spans.contains_key("BF-B"), "class shares are normalised: BF.B -> BF-B");
        assert!(!spans.contains_key("BF.B"));
        // Three junk rows, three different failures, none of them admitted.
        assert!(!spans.contains_key(""), "an empty symbol is not a member of anything");
        assert!(!spans.contains_key("JUNK"), "an unparsable start date drops the row");
        assert!(
            !spans.contains_key("BAD"),
            "a garbled END date drops the row — it must NEVER fall through to None, which would \
             promote a delisted name to a current constituent and reintroduce survivorship in the parser"
        );
        assert_eq!(spans.len(), 4, "AAPL, BF-B, AAL, SBNY — and nothing else");
        assert_eq!(spans["AAL"].len(), 2, "a name that left and came back keeps BOTH spans, not a merged one");

        let aal = &spans["AAL"];
        // THE BOUNDARY, both sides of both ends of the first span.
        assert!(sp500_member_at(aal, d("1996-01-02")), "the start date itself counts");
        assert!(!sp500_member_at(aal, d("1996-01-01")), "the day before does not");
        assert!(sp500_member_at(aal, d("2013-12-08")), "the day before the end still counts");
        assert!(!sp500_member_at(aal, d("2013-12-09")), "the END DATE DOES NOT — half-open, per the 2718-snapshot check");
        // and the gap between the two spans is genuinely out of the index: this is the whole point of
        // keeping a Vec, and a merged first_start..last_end span would answer `true` here.
        assert!(!sp500_member_at(aal, d("2014-06-01")), "the years it was OUT are out");
        assert!(sp500_member_at(aal, d("2015-03-23")), "…and it is back on its re-entry date");

        // An open span has no right edge: still a member at any date at or after the start.
        assert!(sp500_member_at(&spans["AAPL"], d("2026-08-18")));
        assert!(!sp500_member_at(&spans["AAPL"], d("1995-12-31")));
        // A closed one, well past its end, is not — the dead-ticker case the whole feature exists for.
        assert!(!sp500_member_at(&spans["SBNY"], d("2026-08-18")));
        assert!(sp500_member_at(&spans["SBNY"], d("2020-01-02")));

        // No header, no rows, no panic: an unrecognizable document is "no PIT data", never "nobody
        // was ever a member" — the caller must be able to tell those apart by the map being EMPTY.
        assert!(sp500_spans("").is_empty());
        assert!(sp500_spans("<html>404</html>").is_empty());
    }

    /// (#173) The merge is what lets a SECOND index join the point-in-time pool. `pit_pool` builds
    /// its pool from `spans.keys()`, so a name the extra source alone carries arrives in the pool by
    /// being in this map at all — and the empty-map case is the knob's off switch, which every
    /// golden depends on.
    #[test]
    fn merge_spans_unions_two_membership_sources() {
        let d = |s: &str| s.parse::<NaiveDate>().expect("date");
        let base = sp500_spans("ticker,start_date,end_date\nAAPL,1996-01-02,\nEK,1996-01-02,2011-01-27\n");
        let extra = sp500_spans("ticker,start_date,end_date\nLANC,2012-12-01,\nEK,1990-01-01,1995-01-01\n");
        let merged = merge_spans(base.clone(), extra);
        // a name ONLY the second source carries joins the pool — the entire point of the knob
        assert!(merged.contains_key("LANC"), "the extra source's names must reach the pool");
        // a name in BOTH keeps both spans, ordered, rather than one source overwriting the other
        assert_eq!(
            merged["EK"],
            vec![(d("1990-01-01"), Some(d("1995-01-01"))), (d("1996-01-02"), Some(d("2011-01-27")))]
        );
        assert_eq!(merged["AAPL"], base["AAPL"], "the base source is untouched");
        // OFF SWITCH: merging nothing returns the base exactly (non-negotiable #1)
        assert_eq!(merge_spans(base.clone(), MemberSpans::new()), base);
        // and it is symmetric in the sense that matters: no span is lost either way round
        assert_eq!(merge_spans(MemberSpans::new(), base.clone()), base);
    }

    /// (#236) The half of (#217)'s scope decision that (#228) left standing, now OVERTURNED BY
    /// DECISION — and this test does not go away, it changes what it guards. (#228) proved the
    /// exclusion was LIVE AND COSTLY by naming the fund it refused: XDEB.DE (Xtrackers MSCI World
    /// Minimum Volatility, EUR 1.1B, 0.25%, Acc, Full replication, IE) cleared every OTHER leg, so
    /// the array was the whole refusal. (#236) pays that cost the other way and admits it.
    ///
    /// WHAT IS PINNED NOW IS THE ASYMMETRY BETWEEN THE TWO SPELLINGS, which is a real trap and not a
    /// tidiness rule: `sleeve_family_of` keys a factor fund on its `NARROW` TOKEN, so shipping the
    /// alias "min vol" alongside "minimum vol" would key TWO families for ONE exposure and license a
    /// cap of 6 where only 5 tilts exist — the argmax-by-accident (#220) exists to stop. The alias
    /// also admits nothing today, so (#215) refuses it independently.
    #[test]
    fn factor_sleeve_admits_minimum_vol_but_not_its_alias() {
        assert!(FACTOR.contains(&"minimum vol"), "(#236) the spelling XDEB.DE actually carries");
        assert!(!FACTOR.contains(&"min vol"),
            "(#236) the alias would key a SECOND family for the SAME exposure — (#215) and (#220) both refuse it");
        assert_eq!(geo_tier_at("xtrackers msci world minimum volatility ucits etf 1c", 0.0, true, false, 0, 0, 0),
            Some(FACTOR_TIER), "(#236) …and the sleeve claims it, which is what (#228) measured as the cost");
        assert_eq!(geo_tier_at("xtrackers msci world minimum volatility ucits etf 1c", 0.0, false, false, 0, 0, 0),
            None, "(#236) …while the factor knob still gates it, so the sleeve stays optional");
    }

    /// (#272) The family key itself, graded DIRECTLY rather than through `picks::family_key` — which
    /// is exactly the hole `(#271)` was the receipt for: threading a knob into the caller grades the
    /// caller, never the helper above it that interprets the knob.
    ///
    /// Both directions the GEO token gets wrong are pinned here as REAL cases, not toy strings: two
    /// spellings of MSCI Pacific ex Japan (the `(#269)` HMXA leak) must be ONE family, and FTSE
    /// Developed Europe against its ex-UK sibling (`family_first_order`'s own recorded example) must
    /// be TWO. If BF ever stops sharing one literal per index, the first of these reds.
    #[test]
    fn the_family_key_follows_the_index_not_the_geography_word() {
        let mut hsbc = Quote::stub("HMXA.L", "€10.00", "", "HSBC MSCI Pacific ex Japan UCITS ETF USD Acc");
        let mut ishares = Quote::stub("CSPXJ.SW", "€10.00", "", "iShares Core MSCI Pacific ex Japan UCITS ETF");
        hsbc.benchmark = Some("msci pacific ex japan".to_string());
        ishares.benchmark = Some("msci pacific ex japan".to_string());

        // OFF: the GEO token, byte-identical to what shipped before this knob. Non-negotiable #1.
        assert_eq!(sleeve_family_at(&hsbc, false), sleeve_family_of(&hsbc.name),
            "(#272) off = the token, and the token is whatever `sleeve_family_of` says");

        // ON: one index, ONE family -- even though the two names match DIFFERENT GEO tokens, which is
        // precisely how (#269) seated both and had to record the leak.
        assert_eq!(sleeve_family_at(&hsbc, true), Some("msci pacific ex japan"));
        assert_eq!(sleeve_family_at(&hsbc, true), sleeve_family_at(&ishares, true),
            "(#272) same index = same family, whatever word the name happens to carry");

        // …and the MERGE the token cannot see: two different indices under ONE token become two.
        // MSCI World and MSCI World IMI are not the same book — IMI carries small caps, ~99% of
        // investable market cap against ~85% — and `msci world` is a substring of both.
        let mut broad = Quote::stub("IWDA.L", "€10.00", "", "iShares Core MSCI World UCITS ETF USD (Acc)");
        let mut imi = Quote::stub("SPPW.DE", "€10.00", "", "SPDR MSCI World IMI UCITS ETF");
        broad.benchmark = Some("msci world".to_string());
        imi.benchmark = Some("msci world imi".to_string());
        assert_eq!(sleeve_family_of(&broad.name), sleeve_family_of(&imi.name), 
            "premise: the TOKEN collapses these two indices into one family");
        assert_ne!(sleeve_family_at(&broad, true), sleeve_family_at(&imi, true),
            "(#272) …and the INDEX does not, which is the row the old key was deleting");
    }

    /// (#272) MISSING BENCHMARK KEYS AS IT DOES TODAY — non-negotiable #5, and the arm that makes the
    /// ~16% of the pond BF has no index name for safe. Absent data can never newly split a fund away
    /// from its own family, and it can never merge it into one either.
    #[test]
    fn a_fund_with_no_benchmark_keeps_the_geography_key() {
        let named = Quote::stub("A", "€10.00", "", "iShares Core MSCI World UCITS ETF USD (Acc)");
        let mut bench = named.clone();
        bench.benchmark = Some("msci world".to_string());

        assert_eq!(named.benchmark, None, "premise: `stub` leaves BF's index name absent");
        assert_eq!(sleeve_family_at(&named, true), sleeve_family_of(&named.name),
            "(#272) no BF index name -> the GEO token, exactly as it keys today");
        assert_eq!(sleeve_family_at(&named, true), sleeve_family_at(&named, false),
            "(#272) …so for an uncovered fund the knob is a no-op in both positions");
        assert_eq!(sleeve_family_at(&bench, true), Some("msci world"),
            "(#272) and a covered twin still keys on its index");
    }

    /// (#273) `aum_floor_for` is the DECISION the sector floor knob buys, so it is graded here and
    /// directly — `(#271)`'s lesson, which cost a MISSED mutant when a knob was threaded into a call
    /// site while the helper that interpreted it went ungraded. Spell every arm: the sleeve it scopes
    /// to, the sleeve it must not touch, the off position, and the `min` that makes it one-directional.
    #[test]
    fn the_sector_aum_floor_scopes_to_one_sleeve_and_only_downward() {
        // armed, and on ITS sleeve: the sector floor replaces the base one
        assert_eq!(aum_floor_for(SECTOR_TIER, 9e7, 1e9), 9e7, "…kills `tier == SECTOR_TIER` -> `!=`");
        // armed, WRONG sleeve: the base floor stands. This is the whole point of scoping it.
        assert_eq!(aum_floor_for(0, 9e7, 1e9), 1e9, "…kills the tier test being dropped altogether");
        assert_eq!(aum_floor_for(SIZE_TIER, 9e7, 1e9), 1e9, "…and it is not the size sleeve's floor either");
        // off: byte-identical to what shipped, on every tier (non-negotiable #1)
        assert_eq!(aum_floor_for(SECTOR_TIER, 0.0, 1e9), 1e9, "…kills `sector_floor > 0.0` -> `>=`");
        // a sector floor ABOVE the base is a NO-OP, never a raise — the `min` is load-bearing
        assert_eq!(aum_floor_for(SECTOR_TIER, 2e9, 1e9), 1e9, "…kills `min` -> `max`");
    }

    /// (#271) `(#269)` shipped `hold_effective_aum_floor` with its ARMING TEST ungraded: the guard's
    /// own tests thread `strict`/`relaxed` straight into `retain_new_family_only`, so they never call
    /// this helper and CI's mutation gate MISSED its `replace > with <`. That mutant is not cosmetic —
    /// under `relaxed < 0.0` a live 5e8 fails the test, the helper returns `strict`, and the whole
    /// relaxed floor is silently OFF while every other test still passes. Spell all four arms.
    #[test]
    fn the_relaxed_aum_floor_arms_only_on_a_positive_value() {
        // armed: the knob LOWERS the bar, which is the only thing it may ever do
        assert_eq!(hold_effective_aum_floor(1e9, 5e8), 5e8,
            "(#271) a positive relaxed floor is the effective floor — kills `relaxed < 0.0`");
        // off: 0.0 is OFF, so the strict floor stands alone and the lane is byte-identical (non-neg #1)
        assert_eq!(hold_effective_aum_floor(1e9, 0.0), 1e9,
            "(#271) 0.0 is OFF, not a floor of zero — kills `relaxed >= 0.0`, which would admit everything");
        // a negative value is OFF too, and must never become the floor through the `min`
        assert_eq!(hold_effective_aum_floor(1e9, -5e8), 1e9,
            "(#271) a negative relaxed floor cannot arm — kills `relaxed != 0.0`");
        // above the strict floor the `min` makes it a no-op: the knob can only lower, never raise
        assert_eq!(hold_effective_aum_floor(1e9, 2e9), 1e9,
            "(#271) a relaxed floor ABOVE the strict one is a no-op — kills `min` -> `max`");
    }

    /// Pure-logic asserts (no network). White-box: reaches `core` privates via `use super::*`.
    #[test]
    fn pure_logic() {
    assert!((pct_from_high(&[100.0, 80.0, 95.0]) - 5.0).abs() < 1e-9);
    assert_eq!(pct_from_high(&[90.0, 100.0]), 0.0);
    // backtest correlation helpers: perfect monotone -> +1, reversed -> -1, robust ranks
    assert!((pearson(&[1.0, 2.0, 3.0], &[2.0, 4.0, 6.0]).unwrap() - 1.0).abs() < 1e-9);
    assert!((pearson(&[1.0, 2.0, 3.0], &[6.0, 4.0, 2.0]).unwrap() + 1.0).abs() < 1e-9);
    assert!(pearson(&[1.0, 1.0], &[1.0, 1.0]).is_none()); // zero variance
    assert!((pearson(&[1.0, 2.0], &[1.0, 2.0]).unwrap() - 1.0).abs() < 1e-9); // two points ARE enough
    assert!(pearson(&[1.0, 2.0, 3.0], &[1.0, 2.0]).is_none()); // length mismatch
    assert!((spearman(&[1.0, 2.0, 3.0, 4.0], &[10.0, 30.0, 1000.0, 99999.0]).unwrap() - 1.0).abs() < 1e-9); // monotone order -> +1, outlier magnitude ignored
    assert!((spearman(&[1.0, 2.0, 3.0], &[3.0, 2.0, 1.0]).unwrap() + 1.0).abs() < 1e-9);
    assert_eq!(ranks(&[10.0, 30.0, 20.0]), vec![1.0, 3.0, 2.0]);
    assert_eq!(ranks(&[5.0, 5.0, 9.0]), vec![1.5, 1.5, 3.0]); // ties share the average rank
    assert_eq!(market_of("VWCE.DE"), "Germany");
    assert_eq!(market_of("AAPL"), "USA");
    assert_eq!(market_of("BTC-USD"), "Crypto");
    assert_eq!(market_of("BRK-B"), "USA"); // share-class dash is not a coin (same trap as report's r73 fix)
    // nupl_zone: band edges
    assert_eq!(nupl_zone(-0.1), "Capitulation");
    assert_eq!(nupl_zone(0.16), "Hope/Fear");
    assert_eq!(nupl_zone(0.6), "Belief/Denial");
    assert_eq!(nupl_zone(0.8), "Euphoria/Greed");
    // sector_matches: empty filter keeps all; else case-insensitive substring on ANY keyword
    let tech = vec!["Technology".to_string(), "Communication".to_string()];
    assert!(sector_matches("Industrials", &[])); // no filter -> keep everything
    assert!(sector_matches("Information Technology", &tech)); // "Technology" is a substring
    assert!(sector_matches("iShares Tech Sector Technology UCITS", &tech)); // ETF name path
    assert!(!sector_matches("Industrials", &tech));
    // sector_symbol: keep only filter-matching sectors (Yahoo-normalized), all when filter empty
    assert_eq!(
        sector_symbol("AAPL,Apple Inc.,Information Technology,Tech HW,x,y", &tech),
        Some(("AAPL".to_string(), "Information Technology".to_string()))
    );
    assert_eq!(sector_symbol("GOOGL,Alphabet,Communication Services,x", &tech).map(|(s, _)| s), Some("GOOGL".to_string()));
    assert_eq!(sector_symbol("BF.B,Brown-Forman,Information Technology,x", &tech).map(|(s, _)| s), Some("BF-B".to_string())); // '.'->'-'
    // European venue suffixes are already Yahoo form — the class-share dash rewrite must NOT touch them
    assert_eq!(sector_symbol("AAF.L,Airtel Africa PLC", &[]).map(|(s, _)| s), Some("AAF.L".to_string()));
    assert_eq!(sector_symbol("ADS.DE,adidas AG", &[]).map(|(s, _)| s), Some("ADS.DE".to_string()));
    assert_eq!(sector_symbol("MMM,3M,Industrials,x", &tech), None);
    assert_eq!(sector_symbol("AMZN,Amazon,Consumer Discretionary,x", &tech), None); // GICS quirk: not tech
    assert_eq!(sector_symbol("MMM,3M,Industrials,x", &[]).map(|(s, _)| s), Some("MMM".to_string())); // empty filter -> all sectors
    // quoted comma in the Security NAME shifts the sector one column right — must still read the sector
    assert_eq!(
        sector_symbol("CASY,\"Casey's General Stores, Inc.\",Consumer Staples,x", &[]),
        Some(("CASY".to_string(), "Consumer Staples".to_string()))
    );
    // (Item 32) a 2-column list (Symbol,Name) has no sector -> kept under "other" (not dropped),
    // but a sector-restricted filter still excludes it
    assert_eq!(sector_symbol("PDD,PDD Holdings", &[]), Some(("PDD".to_string(), "other".to_string())));
    assert_eq!(sector_symbol("PDD,PDD Holdings", &tech), None);
    // (Item 32) wiki_constituents: real shape of the Wikipedia constituents table — symbol anchor in
    // cell 0, sector text in cell 2; header row skipped; no table id -> empty (pond drops, no crash)
    let wiki = r#"<table class="wikitable sortable" id="constituents">
<tbody><tr><th>Symbol</th><th>Security</th><th>GICS Sector</th></tr>
<tr><td style="x"><a href="y" data-mw='{"params":{"1":{"wt":"AA"}}}'>AA</a></td>
<td><a href="//w/Alcoa">Alcoa</a></td><td>Materials</td><td>Aluminum</td></tr>
<tr><td><a>BRK.B</a></td><td><a>Berkshire</a></td><td>Financials</td><td>x</td></tr></tbody></table>"#;
    assert_eq!(
        wiki_constituents(wiki, &[]),
        vec![("AA".to_string(), "Materials".to_string()), ("BRK-B".to_string(), "Financials".to_string())]
    );
    assert_eq!(wiki_constituents(wiki, &["Financials".to_string()]).len(), 1); // sector filter applies
    assert!(wiki_constituents("<html>no table here</html>", &[]).is_empty());
    // euronext_lisbon_symbols: symbol at row index 2 -> `<SYM>.LS`; odd/empty cells dropped; no aaData -> []
    let es = serde_json::json!({"aaData": [
        ["<a href=x>GALP ENERGIA</a>", "PTGAL0AM0009", "GALP", "<div>XLIS</div>", "EUR 18", "0.1%", "12:00"],
        ["<a>EDP</a>", "PTEDP0AM0009", "EDP", "<div>XLIS</div>", "EUR 3", "-0.2%", "12:00"],
        ["bad", "isin", "", "x", "y", "z", "w"],   // empty symbol -> dropped
        ["bad", "isin", "FOO BAR", "x", "y", "z", "w"], // non-alnum symbol -> dropped
    ]});
    assert_eq!(euronext_lisbon_symbols(&es), vec!["GALP.LS".to_string(), "EDP.LS".to_string()]);
    assert!(euronext_lisbon_symbols(&serde_json::json!({})).is_empty()); // no aaData -> empty leg, not a crash
    // euronext_track_isins: ISIN at row index 1; non-ISIN-shaped cells dropped; no aaData -> []
    let et = serde_json::json!({"aaData": [
        ["<a data-title-hover=\"iShares X\">X</a>", "IE0007G78AC4", "ASIG", "<div>XAMC</div>"],
        ["<a>Y</a>", "LU2870272650", "DXUSH", "<div>ETFP</div>"],
        ["bad", "not-an-isin", "Z", "x"],       // wrong shape -> dropped
        ["bad", "ie0007g78ac4", "Z", "x"],      // lowercase prefix -> dropped
    ]});
    assert_eq!(euronext_track_isins(&et), vec!["IE0007G78AC4".to_string(), "LU2870272650".to_string()]);
    assert!(euronext_track_isins(&serde_json::json!({})).is_empty()); // no aaData -> empty leg, not a crash
    // six_fund_isins: [ISIN, ShortName] rows; ETF/UCITS-named kept, mutual funds + bad ISINs dropped
    let six = serde_json::json!({"rowData": [
        ["IE00B5BMR087", "iShares Core S&P 500 ETF"],
        ["LU2870272650", "D-X MSCI USA Screened UCITS"],
        ["AT0000A255C8", "LGT PB Conservative USD R"],  // mutual fund -> dropped
        ["not-an-isin", "Some ETF"],                     // bad ISIN -> dropped
    ]});
    assert_eq!(six_fund_isins(&six), vec!["IE00B5BMR087".to_string(), "LU2870272650".to_string()]);
    assert!(six_fund_isins(&serde_json::json!({})).is_empty()); // no rowData -> empty leg, not a crash
    // firds_latest_fulins_link: both registry shapes, newest FULINS_C wins, non-C files ignored
    let esma = serde_json::json!({"response": {"docs": [
        {"file_name": "FULINS_C_20260627_01of01.zip", "download_link": "https://x/old.zip"},
        {"file_name": "FULINS_C_20260704_01of01.zip", "download_link": "https://x/new.zip"},
        {"file_name": "FULINS_D_20260711_01of01.zip", "download_link": "https://x/wrong-class.zip"},
    ]}});
    assert_eq!(firds_latest_fulins_link(&esma).as_deref(), Some("https://x/new.zip"));
    let fca = serde_json::json!({"hits": {"hits": [
        {"_source": {"file_name": "FULINS_C_20260606_01of01.zip", "download_link": "https://y/old.zip"}},
        {"_source": {"file_name": "FULINS_C_20260620_01of01.zip", "download_link": "https://y/new.zip"}},
    ]}});
    assert_eq!(firds_latest_fulins_link(&fca).as_deref(), Some("https://y/new.zip"));
    assert!(firds_latest_fulins_link(&serde_json::json!({})).is_none()); // reshaped -> None, not a crash
    // firds_etf_isins: CFI CE* + ETF/UCITS name + EU domicile kept; mutual funds (CI*), US funds,
    // non-ETF names dropped; single-line (ESMA) and pretty-printed (FCA) records both parse
    let xml = "<FinInstrmGnlAttrbts><Id>IE000HN2PIB9</Id><FullNm>AXA IM Nasdaq 100 UCITS ETF</FullNm><ShrtNm>AXA/NDX</ShrtNm><ClssfctnTp>CEOGBS</ClssfctnTp></FinInstrmGnlAttrbts>\
         <FinInstrmGnlAttrbts><Id>LU0334293981</Id><FullNm>Acatis Champions UCITS</FullNm><ShrtNm>ACATIS</ShrtNm><ClssfctnTp>CIOIES</ClssfctnTp></FinInstrmGnlAttrbts>\
         <FinInstrmGnlAttrbts><Id>US46437F1027</Id><FullNm>iShares ESG Aware ETF</FullNm><ClssfctnTp>CEOGBS</ClssfctnTp></FinInstrmGnlAttrbts>\
         <FinInstrmGnlAttrbts><Id>DK0060749877</Id><FullNm>Sydinvest Formue Akk A</FullNm><ClssfctnTp>CEOGBS</ClssfctnTp></FinInstrmGnlAttrbts>\n\
         <FinInstrmGnlAttrbts>\n  <Id>LU2523866023</Id>\n  <FullNm>Xtrackers Global Bond UCITS ETF</FullNm>\n  <ShrtNm>XGLB</ShrtNm>\n  <ClssfctnTp>CEOGBS</ClssfctnTp>\n</FinInstrmGnlAttrbts>";
    assert_eq!(
        firds_etf_isins(xml),
        vec!["IE000HN2PIB9".to_string(), "LU2523866023".to_string()]
    );
    assert!(firds_etf_isins("").is_empty()); // empty/garbage file -> empty leg, not a crash
    // hold_suitable: broad + cheap + physical + Acc + large + UCITS -> H; any leg failing -> no H
    let hold = |name: &str, ter: Option<f64>, repl: Option<&'static str>, use_: Option<&'static str>, aum: Option<f64>| {
        let mut q = Quote::stub("X", "", "", name);
        q.expense_ratio = ter;
        q.replication = repl;
        q.use_of_profits = use_;
        q.aum_eur = aum;
        hold_suitable(&q)
    };
    assert!(hold("Vanguard S&P 500 UCITS ETF USD Acc", Some(0.07), Some("Full"), Some("Acc"), Some(28.8e9))); // VUAA
    assert!(hold("State Street SPDR S&P 500 UCITS ETF", Some(0.03), Some("Full"), Some("Acc"), Some(15.0e9))); // SPYL
    // (#233) AUM5's verdict is CONFIG-DEPENDENT now, the same way (#210)/(#218) made their exemplars
    // so, and it is spelled off the knob rather than as a literal for the same reason: the code
    // default is false and tests/ci-settings.yaml ships true, so a hardcoded `!` asserts the opposite
    // of the shipped answer in one of the two regimes CI runs. The unconditional halves live in the
    // `miss_swap` pins below, which pass the flag instead of reading it.
    assert_eq!(hold("Amundi S&P 500 Swap UCITS ETF", Some(0.15), Some("Swap"), Some("Acc"), Some(2.6e9)),
        crate::config::hold_allow_swap(),
        "a swap fund is hold-suitable EXACTLY when the knob admits it, in either regime");
    // (#218) a sector fund is still not a core — but the exemplar had to change. "iShares S&P 500
    // Information Technology" is the LARGEST fund the sector sleeve admits (IITU.L, EUR 15.6B), so
    // with `hold_sector_sleeve` armed this line asserted the opposite of the shipped answer. VanEck
    // Semiconductor is refused a step EARLIER and by every knob setting: it names no index at all,
    // which is the invariant `SECTOR_GEO` preserves. The knob-off placement of the S&P 500 fund is
    // pinned directly, on `geo_tier_at`, in the (#218) block below.
    assert!(!hold("VanEck Semiconductor UCITS ETF", Some(0.35), Some("Full"), Some("Acc"), Some(2.5e9))); // sector, no geography
    // (#239) CONFIG-DEPENDENT now, and spelled off the knob for the reason the swap and
    // minimum-volatility lines above are: the code default is 0 and tests/ci-settings.yaml opens it,
    // so a hardcoded `!` would assert the opposite of the shipped answer in one of the two regimes
    // CI runs. This is NASD.L's shape, the largest fund the Nasdaq-100 sleeve admits (EUR 5.7B); the
    // knob-off placement is pinned directly, on `geo_tier_at`, in the (#239) block below.
    assert_eq!(hold("Amundi Nasdaq-100 UCITS ETF", Some(0.22), Some("Full"), Some("Acc"), Some(5.8e9)),
        crate::config::hold_per_tier_nasdaq() > 0,
        "(#239) a Nasdaq-100 tracker is hold-suitable EXACTLY when the sleeve is open, in either regime");
    // (#240) CONFIG-DEPENDENT now, and spelled off the knob for the reason the swap, Nasdaq and
    // minimum-volatility lines above are. The comment this replaces read "no TER (venue fund) -> not
    // vouched cheap", which was the whole non-negotiable #5 breach in one clause: an absent datum is
    // not a claim that a fund is expensive. The unconditional halves live in the `miss_ter` pins
    // below, which pass the flag instead of reading it.
    assert_eq!(hold("Vanguard S&P 500 UCITS ETF", None, Some("Full"), Some("Acc"), Some(28.8e9)),
        crate::config::hold_allow_unknown_ter(),
        "(#240) an unknown TER is hold-suitable EXACTLY when the knob admits it, in either regime");
    assert!(!hold("Apple", None, None, None, None)); // a stock -> false
    assert!(hold("Vanguard FTSE All-World UCITS ETF USD Acc", Some(0.22), Some("Full"), Some("Acc"), Some(15e9))); // VWCE: 0.22% all-world under the 0.25 cap
    assert!(!hold("Vanguard FTSE All-World UCITS ETF USD Acc", Some(0.30), Some("Full"), Some("Acc"), Some(15e9))); // 0.30% too dear for a core
    assert!(!hold("iShares MSCI World EUR Hedged UCITS ETF Acc", Some(0.20), Some("Full"), Some("Acc"), Some(5e9))); // hedged class: hedge-cost drag, not the canonical core
    // (#236) CONFIG-DEPENDENT now, and spelled off the knob for the reason the swap line above is:
    // the code default is false and tests/ci-settings.yaml ships true, so a hardcoded `!` would
    // assert the opposite of the shipped answer in one of the two regimes CI runs.
    assert_eq!(hold("Xtrackers MSCI World Minimum Volatility UCITS ETF", Some(0.25), Some("Full"), Some("Acc"), Some(1.1e9)),
        crate::config::hold_factor_sleeve(),
        "(#236) XDEB.DE is hold-suitable EXACTLY when the factor sleeve is open, in either regime");
    assert!(!hold("BNP PARIBAS EASY II MSCI World PAB UCITS ETF Acc", Some(0.20), Some("Full"), Some("Acc"), Some(1.5e9))); // PAB = Paris-Aligned Benchmark, an ESG screen (live CORE receipt)

    // (#202) a world small-cap fund that clears every other leg is refused on the NAME while the size
    // sleeve is off — the non-negotiable-#1 proof that the knob ships neutral.
    // (#210) The cap is PASSED IN rather than read, because tests/ci-settings.yaml now SHIPS 0.35 and
    // a knob-reading assertion here would claim opposite things in the two config regimes CI runs.
    // Both directions are pinned: off refuses on the name, on admits — which is the knob's whole job.
    let world_small_q = {
        let mut q = Quote::stub("X", "", "", "iShares MSCI World Small Cap UCITS ETF");
        q.expense_ratio = Some(0.35);
        q.replication = Some("Opt");
        q.use_of_profits = Some("Acc");
        q.aum_eur = Some(3e9);
        q
    };
    assert_eq!(
        hold_miss_leg_with(&world_small_q, false, false, 0.0, false, false, 0, 0, 0).map(|(leg, _)| leg),
        Some(0),
        "sleeve off -> refused at leg 0 on the name, whatever its facts"
    );
    assert!(
        hold_miss_leg_with(&world_small_q, false, false, 0.35, false, false, 0, 0, 0).is_none(),
        "sleeve on -> the same fund is admitted; this is the row (#210) shipped"
    );

    // (#202) …and the sleeve's own admission rule, exercised directly with the cap passed in, because
    // `hold_size_sleeve_ter` is a process-wide OnceLock read from config that no test can flip.
    // Names are pre-lowercased — that is the contract of every fn in this family.
    let world_small = "ishares msci world small cap ucits etf";
    assert_eq!(size_sleeve_tier(world_small, "small", 0.0), None, "0.0 = sleeve off");
    assert_eq!(size_sleeve_tier(world_small, "small", 0.35), Some(SIZE_TIER), "cap on -> the ninth sleeve");
    // a SECOND narrow token still refuses: a small-cap ESG fund is an ESG fund
    assert_eq!(size_sleeve_tier("amundi msci world small cap esg ucits etf", "small", 0.35), None);
    assert_eq!(size_sleeve_tier("spdr msci europe small cap eur hedged ucits etf", "small", 0.35), None);
    // no geography at all -> not a world index, whatever its market cap
    assert_eq!(size_sleeve_tier("global x small cap ucits etf", "small", 0.35), None);
    // (#229) …and a REGIONAL geography earns it too, reversing (#210). XXSC.DE is the live receipt
    // both ways: the single fund (#202)'s probe admitted, the single fund (#210) evicted, and the
    // single fund the (#229) census re-admits — the only regional small-cap ETF in a 4594-quote pond
    // that clears every leg at the shipped 0.35% ceiling.
    assert_eq!(
        size_sleeve_tier("xtrackers msci europe small cap ucits etf", "small", 0.35),
        Some(SIZE_TIER),
        "(#229) tier 5 is a region and the sleeve now takes regions; SLEEVE[8] says \"small-cap\""
    );
    assert_eq!(
        size_sleeve_tier("ishares msci usa small cap ucits etf", "small", 0.35),
        Some(SIZE_TIER),
        "the US is no different — every tier geo_hit can return earns the sleeve"
    );
    // every tier earns it, so the conjunct that survives is PRESENCE of a geography and nothing
    // more. "global x small cap" below is the only pin proving `geo_hit` is still consulted at all:
    // delete it and dropping the whole conjunct would go ungraded.
    assert_eq!(
        size_sleeve_tier("vanguard ftse all-world small cap ucits etf", "small", 0.35),
        Some(SIZE_TIER),
        "all-world small cap is the broadest form of the exposure"
    );
    // (#230) the US small-cap indices GEO could not spell, and the two-step path they walk: GEO now
    // gives them a tier, NARROW's "small" takes it straight back, and the SLEEVE is what readmits
    // them — so the tokens add a small-cap row and can never add a broad-US one.
    assert_eq!(geo_hit("state street spdr russell 2000 us small cap ucits etf"), Some(3),
        "(#230) russell 1000 was spelled and russell 2000 was not; R2US.L (EUR 4.6B, 0.30%) is the row");
    assert_eq!(geo_hit("ishares s&p smallcap 600 ucits etf usd (dist)"), Some(3),
        "the second US small-cap index — INERT in today's pond (this one is Dist), shipped as the pair");
    assert_eq!(geo_hit("vanguard funds plc - vanguard ftse global small-cap ucits etf usd acc"), Some(0),
        "FTSE Global Small Cap is developed PLUS emerging, so it is tier 0 and not a US spelling");
    assert_eq!(geo_tier_at("state street spdr russell 2000 us small cap ucits etf", 0.0, false, false, 0, 0, 0), None,
        "…and with the sleeve OFF, NARROW still refuses it: a size tilt never reaches the broad US sleeve");
    assert_eq!(
        size_sleeve_tier("state street spdr russell 2000 us small cap ucits etf", "small", 0.35),
        Some(SIZE_TIER),
        "(#230) with the sleeve on, the SLEEVE is what readmits it — tier 8, not tier 3"
    );
    // …and the three tokens key three DISTINCT families, which is what earns `hold_per_tier_size`.
    // A collapse here would spend the new rows on wrappers, the failure (#197) forbids.
    assert_eq!(geo_family_of("state street spdr russell 2000 us small cap ucits etf"), Some("russell 2000"));
    assert_eq!(geo_family_of("ishares s&p smallcap 600 ucits etf usd (dist)"), Some("s&p smallcap 600"));
    assert_eq!(geo_family_of("vanguard funds plc - vanguard ftse global small-cap ucits etf usd acc"),
        Some("ftse global small"));
    // (#231) NORTH AMERICA — the last spelling the corrected blind-spot census leaves standing, and
    // unlike the (#230) pair it reaches the broad US sleeve DIRECTLY: the name carries no tilt word,
    // so NARROW never fires and no sleeve has to readmit it.
    assert_eq!(geo_hit("vanguard ftse north america ucits etf usd accumulation"), Some(3),
        "(#231) VNRA.L (EUR 2.7B, 0.08%) sat in the blind spot because GEO had no word for its index");
    assert_eq!(geo_tier_at("vanguard ftse north america ucits etf usd accumulation", 0.0, false, false, 0, 0, 0), Some(3),
        "…and it needs no sleeve to get there, unlike every (#230) name");
    // …and it is a FOURTH family, which is the whole of what earns `hold_per_tier_us`. Collapsing it
    // onto any of the three the sleeve already prints would spend the new row on a wrapper.
    assert_eq!(geo_family_of("vanguard ftse north america ucits etf usd accumulation"),
        Some("ftse north america"));
    for (other, why) in [
        ("state street spdr s&p 500 ucits etf usd acc", "s&p 500"),
        ("xtrackers msci usa ucits etf 1c", "msci usa"),
        ("l&g us equity ucits etf", " us equity"),
    ] {
        assert_ne!(geo_family_of("vanguard ftse north america ucits etf usd accumulation"),
            geo_family_of(other), "north america must not collapse onto {why}");
        assert_eq!(geo_tier_at(other, 0.0, false, false, 0, 0, 0), Some(3), "{why} is still tier 3");
    }
    // A BARE "north america" IS STILL REJECTED for the reason (#230) rejected a bare "global
    // small": it would file two different indices under one family. What ENDED in (#282) is the
    // second half of (#231)'s stance — "MSCI North America must stay unspellable UNTIL A FUND OF
    // ITS OWN IS MEASURED INTO THE CENSUS". IVNA.DE (EUR 0.9B, 0.08%) is that fund, so the MSCI
    // spelling ships PROVIDER-PREFIXED, which is what (#231) said the token had to be.
    assert_eq!(geo_hit("invesco msci north america swap ucits etf usd acc"), Some(3),
        "(#282) (#231)'s pre-registered condition fired: a fund of its own reached the census");
    // AND THE SEPARATION IS THE POINT. Two provider-prefixed tokens, two families, never one.
    assert_ne!(geo_family_of("invesco msci north america swap ucits etf usd acc"),
        geo_family_of("vanguard ftse north america ucits etf usd accumulation"),
        "(#282) MSCI and FTSE North America are different indices and must key differently");
    assert_eq!(geo_family_of("invesco msci north america swap ucits etf usd acc"),
        Some("msci north america"), "…and the provider prefix is the family key, per (#231)");
    // THE GUARD THAT MUST NOT MOVE: the FTSE fund still answers its own token. If a future edit
    // widened either entry to a bare "north america", this is what reddens.
    assert_eq!(geo_family_of("vanguard ftse north america ucits etf usd accumulation"),
        Some("ftse north america"), "(#282) (#231)'s key is untouched — the new token went in beside it");

    // (#230) "global small" was REJECTED as the tier-0 spelling and this is why: it would file three
    // unrelated strategies under one family. Both of these must stay geographically unspellable.
    assert_eq!(geo_hit("robeco nextgen global small-cap equity ucits etf usd acc"), None,
        "an ACTIVE global smaller-companies fund is not the FTSE Global Small Cap index");
    assert_eq!(geo_hit("jupiter origin global smaller companies active ucits etf usd acc"), None,
        "…nor is this one; (#215)'s specific-tokens-only rule is what keeps them out");
    // (#229) and the regression this round turns on: the widened sleeve must buy FAMILIES, not
    // wrappers. A size fund falls through to `geo_family_of`, so the two funds the census clears key
    // DIFFERENT families and the sleeve prints two rows under the shared ≤3 cap. Were they to
    // collapse, (#197)'s invariant would spend the new row on a second wrapper of the first.
    assert_ne!(
        sleeve_family_of("iShares MSCI World Small Cap UCITS ETF USD (Acc)"),
        sleeve_family_of("Xtrackers MSCI Europe Small Cap UCITS ETF 1C"),
        "world and Europe small cap are two families; a shared one would make the widening vacuous"
    );
    // (#211) the EM spelling gap and the eurozone trap it opens, pinned together. The token has
    // a TRAILING SPACE for exactly one reason and this is it: "MSCI EMU" is a real €3.9B fund.
    assert_eq!(geo_tier_at("ishares core msci em imi ucits etf usd (acc)", 0.0, false, false, 0, 0, 0), Some(2),
        "the €34.8B name the census found; \"emerging\" is a plain substring and cannot see EM");
    assert_eq!(geo_tier_at("ishares msci em ucits etf usd (acc)", 0.0, false, false, 0, 0, 0), Some(2),
        "and the plain one, with nothing after EM but UCITS");
    assert_eq!(geo_tier_at("ubs core msci emu ucits etf eur acc", 0.0, false, false, 0, 0, 0), None,
        "EMU is the EUROZONE — drop the trailing space and this reads as emerging markets");
    assert_eq!(geo_tier_at("ishares vii plc - ishares msci em asia etf usd acc", 0.0, false, false, 0, 0, 0), None,
        "a region inside a region: GEO gives it a tier, NARROW takes it back");
    assert_eq!(geo_tier_at("ishares msci em ex china ucits etf usd acc", 0.0, false, false, 0, 0, 0), None,
        "excluding the largest constituent is a bet, and no China sleeve completes the partition");
    assert_eq!(geo_tier_at("amundi msci emerging ex china ucits etf acc", 0.0, false, false, 0, 0, 0), None,
        "(#235) EMXC.L — the SAME carve-out spelled out in full, which \"em ex\" cannot see");
    assert_eq!(geo_tier_at("ubs core msci em ucits etf usd acc", 0.0, false, false, 0, 0, 0), Some(2),
        "(#235) …and a BROAD EM fund is untouched: the token needs the \" ex\" to fire");
    assert_eq!(geo_tier_at("vanguard ftse emerging markets ucits etf usd acc", 0.0, false, false, 0, 0, 0), Some(2),
        "(#235) …including the spelling that carries \"emerging\" with no carve-out after it");
    // (#213) the Japan / Asia-Pacific split, and the abbreviation that made the split worth making.
    assert_eq!(geo_tier_at("ishares vii plc - ishares core msci pac ex-jpn etf usd acc", 0.0, false, false, 0, 0, 0), Some(7),
        "the €3.5B name the blind-spot census found; only \"msci pac \" can spell iShares' Pac ex-Jpn");
    assert_eq!(geo_tier_at("ishares core msci pacific ex japan ucits etf", 0.0, false, false, 0, 0, 0), Some(7),
        "the spelled-out form lands in the SAME sleeve — one exposure, one tier");
    assert_eq!(geo_tier_at("ishares core msci japan imi ucits etf usd (acc)", 0.0, false, false, 0, 0, 0), Some(6),
        "the split did not move Japan: tiers 0-6 are byte-identical to before (#213)");
    assert_eq!(geo_tier_at("xtrackers msci japan ucits etf 1c", 0.0, false, false, 0, 0, 0), Some(6),
        "and neither did the other two rows the Japan sleeve already printed");
    assert_eq!(geo_tier_at("amundi index msci pacific ucits etf dr", 0.0, false, false, 0, 0, 0), Some(7),
        "plain MSCI Pacific INCLUDES Japan — which is why the sleeve is labelled Asia-Pacific, not ex-Japan");
    assert_eq!(geo_tier_at("texas pacific land corporation", 0.0, false, false, 0, 0, 0), None,
        "both tokens are MSCI-qualified: a bare \"pacific\" is a company name, and TPL is in the pond");

    // (#215) the three spellings the GEO blind spot proved missing, pinned on their REAL live names.
    assert_eq!(geo_tier_at("vanguard ftse japan ucits etf usd accumulation", 0.0, false, false, 0, 0, 0), Some(6),
        "the Japan sleeve already existed; only FTSE's wording of it was unreachable");
    assert_eq!(geo_tier_at("amundi prime global ucits etf acc", 0.0, false, false, 0, 0, 0), Some(1),
        "DEVELOPED markets — Amundi's Prime range omits the index name from the fund name");
    assert_eq!(geo_tier_at("amundi prime all country world ucits etf acc", 0.0, false, false, 0, 0, 0), Some(0),
        "...and its ACWI sibling must still file at tier 0: the two Prime funds share no token");
    assert_eq!(geo_tier_at("l&g us equity ucits etf", 0.0, false, false, 0, 0, 0), Some(3));
    // the LEADING SPACE on " us equity", pinned as load-bearing. `hold_name_tokens` ships OFF, so
    // the match is a bare `contains` and the space is the whole guard. Drop it and this reads Some(3).
    assert_eq!(geo_tier_at("fidelity focus equity ucits etf", 0.0, false, false, 0, 0, 0), None,
        "\"foc-us equity\" is the mid-word accident the leading space exists to refuse");
    assert_eq!(geo_tier_at("xtrackers msci usa equity ucits etf", 0.0, false, false, 0, 0, 0), Some(3),
        "\" usa equity\" does not match \" us equity\"; `msci usa` files it at the same tier anyway");
    // the blind spot is mostly FIXED INCOME, and no new token may reach it. GEO is the ONLY thing
    // keeping bonds out of an equity table — `NARROW` has no bond token and there is no
    // asset-class leg — so these are the guard on the whole round, not decoration.
    for bond in [
        "ishares iii public limited company - ishares global aggregate bond ucits etf",
        "vanguard usd treasury bond ucits etf usd accumulation",
        "amundi core euro government bond ucits etf acc",
        "xtrackers ii eur corporate bond ucits etf 1c",
    ] {
        assert_eq!(geo_tier_at(bond, 0.0, false, false, 0, 0, 0), None, "{bond}: a bond fund must never reach a sleeve");
    }
    // ...and the single-country names stay refused: a blind spot is a name GEO cannot spell, which
    // is a different question from whether the lane wants it.
    for narrow in [
        "xtrackers dax ucits etf 1c",
        "franklin ftse india ucits etf",
        "vanguard ftse 100 ucits etf gbp accumulation",
        "ubs core msci emu ucits etf eur acc",
    ] {
        assert_eq!(geo_tier_at(narrow, 0.0, false, false, 0, 0, 0), None, "{narrow}: single-country is not a broad sleeve");
    }
    // (#216) "world ex <anything>" is not the ex-US sleeve. Each of these was live in the pond and
    // filed at tier 4 by the bare "world ex" token; NARROW now refuses them before `geo_hit` runs.
    // The tier-1 assertion is the point: these names ALSO carry "msci world", so a fix that only
    // tightened the tier-4 token would have relocated the misfile instead of removing it.
    for bet in [
        "amundi index solutions - amundi msci world ex europe etf-c eur",
        "amundi msci world ex emu ucits etf acc",
        "ubs msci world ex mega cap ucits etf usd acc",
    ] {
        assert_eq!(geo_tier_at(bet, 0.0, false, false, 0, 0, 0), None, "{bet}: a world-minus-region bet is not a sleeve");
    }
    // ...and the ex-US sleeve itself is UNTOUCHED — both incumbents and the FTSE spellings still
    // reach tier 4. `world ex us` (space) and `ex-usa` (hyphen) are two spellings of one partition.
    for exus in [
        "xtrackers msci world ex usa ucits etf 1c usd",              // EXUS.DE, incumbent
        "ishares msci world ex-usa ucits etf usd (acc)",             // IXUA.DE, incumbent
        "xtrackers ftse all world ex us etf 1c usd",                 // AWEX.DE
        "vanguard funds plc - vanguard ftse all-world ex-u.s. ucits etf usd dist",
    ] {
        assert_eq!(geo_tier_at(exus, 0.0, false, false, 0, 0, 0), Some(4), "{exus}: world-minus-US IS a partition");
    }

    // (#217) the world FACTOR sleeve. Every name here is LIVE in the pond, and the funds that
    // qualify are the ones the sleeve was built to admit — one per factor family, all clearing the
    // BASE 0.25% cap, which is why this sleeve carries no ceiling of its own.
    // (#228) FOUR of them now, re-censused 2026-09-03: momentum joined at the same base cap.
    for (fund, why) in [
        ("invesco msci world equal weight ucits etf usd accumulating", "MWEP.L, 0.20%, €1.6B"),
        ("xtrackers msci world quality ucits etf 1c", "XDEQ.DE, 0.25%, €2.8B"),
        ("xtrackers msci world value ucits etf 1c", "XDEV.DE, 0.25%, €3.7B"),
        // tier 0 rather than tier 1, and refused LATER on TER (0.39%) — placement is not admission
        ("invesco rafi all-world fundamental value ucits etf", "PSRW.L, an all-world factor fund"),
        // (#228) the fourth family, and the fund the census found clearing every leg at the BASE
        // 0.25% cap — which is why this sleeve still carries no TER ceiling of its own
        ("xtrackers msci world momentum ucits etf 1c", "XDEM.SW, 0.25%, €1.9B"),
        ("ishares edge msci world momentum factor ucits etf", "the other spelling of the same family"),
        // (#236) the FIFTH family, and the fund (#228) named as the live cost of excluding it
        ("xtrackers msci world minimum volatility ucits etf 1c", "XDEB.DE, 0.25%, €1.1B"),
    ] {
        assert_eq!(geo_tier_at(fund, 0.0, true, false, 0, 0, 0), Some(FACTOR_TIER), "{why}: the factor sleeve claims it");
        assert_eq!(geo_tier_at(fund, 0.0, false, false, 0, 0, 0), None, "{why}: …and refuses it with the knob off");
        assert_eq!(geo_tier_at(fund, 0.35, false, false, 0, 0, 0), None, "{why}: the SIZE knob does not open this sleeve");
    }
    // …and the negatives, which are what keep the sleeve from filling on the wrong axis.
    for (no, why) in [
        // REGIONAL: region × factor is two bets wearing the name of one — `FACTOR_GEO` is [0, 1]
        ("ishares edge msci usa quality factor ucits etf usd (acc)", "a US quality fund is not world"),
        // CROSSED: a second NARROW token disqualifies, exactly as it does for the size sleeve
        ("ubs msci world quality esg ucits etf usd acc", "ESG-crossed is still an ESG fund"),
        ("ishares msci world small cap value ucits etf", "size-crossed claims two sleeves at once"),
        // (#236) the min-vol line that stood here MOVED TO THE POSITIVES above. (#228)'s scope
        // decision is now fully overturned — momentum went first, volatility followed. What stays
        // refused is the ALIAS, and that is pinned on the array itself rather than on a name.
        ("ishares edge msci world min vol ucits etf usd (acc)", "\"min vol\" is the alias (#236) refuses"),
    ] {
        assert_eq!(geo_tier_at(no, 0.0, true, false, 0, 0, 0), None, "{no}: {why}");
        assert_eq!(geo_tier_at(no, 0.35, true, false, 0, 0, 0), None, "{no}: {why} — with BOTH sleeves open");
    }
    // the sleeve is ADDITIVE: a plain world tracker is untouched by the knob, at either setting
    for (plain, tier) in [
        ("ishares core msci world ucits etf usd (acc)", 1),
        ("vanguard ftse all-world ucits etf usd accumulation", 0),
        ("xtrackers msci world ex usa ucits etf 1c usd", 4),
    ] {
        assert_eq!(geo_tier_at(plain, 0.0, false, false, 0, 0, 0), Some(tier), "{plain}: shipped placement");
        assert_eq!(geo_tier_at(plain, 0.0, true, false, 0, 0, 0), Some(tier), "{plain}: …unmoved by the factor knob");
    }
    // (#218) the world SECTOR sleeve. Every name here is LIVE in the 2026-09-02 pond, and all nine
    // funds that clear every remaining leg are represented — five families across two geographies,
    // all inside the BASE 0.25% cap, which is why this sleeve carries no ceiling of its own either.
    for (fund, why) in [
        // tier 3, the S&P 500 sector suite — and the four names that prove `SECTOR_OK` is needed:
        // every one of them carries the bare word "sector" as a SECOND narrow token
        ("ishares s&p 500 information technology sector ucits etf usd (acc)", "IITU.L, 0.15%, EUR 15.6B"),
        ("ishares s&p 500 health care sector ucits etf usd (acc)", "IUHC.L, 0.15%, EUR 2.6B"),
        ("ishares s&p 500 financials sector ucits etf usd (acc)", "UIFS.L, 0.15%, EUR 2.1B"),
        ("ishares s&p 500 energy sector ucits etf usd (acc)", "IESU.L, 0.15%, EUR 1.2B"),
        // tier 1, the MSCI World sector suite — no "sector" token, so these pass the conjunct plain
        ("xtrackers msci world information technology ucits etf 1c", "XDWT.L, 0.25%, EUR 5.0B"),
        ("xtrackers msci world health care ucits etf 1c", "XDWH.L, 0.25%, EUR 3.3B"),
        ("xtrackers msci world energy ucits etf 1c", "XDW0.L, 0.25%, EUR 1.7B"),
        ("xtrackers msci world financials ucits etf 1c", "XDWF.L, 0.25%, EUR 1.2B"),
        ("xtrackers msci world industrials ucits etf 1c", "XDWI.L, 0.25%, EUR 1.2B"),
    ] {
        assert_eq!(geo_tier_at(fund, 0.0, false, true, 0, 0, 0), Some(SECTOR_TIER), "{why}: the sector sleeve claims it");
        assert_eq!(geo_tier_at(fund, 0.0, false, false, 0, 0, 0), None, "{why}: …and refuses it with the knob off");
        assert_eq!(geo_tier_at(fund, 0.35, true, false, 0, 0, 0), None, "{why}: neither OTHER sleeve opens this one");
    }
    // …and the negatives. The first is the one the whole `SECTOR_GEO` decision turns on.
    for (no, why) in [
        // NO GEOGRAPHY AT ALL: the invariant every CORE row holds — a fund must name a broad index.
        // These are the highest-CAGR sector funds in the pond and they STILL do not get in.
        ("vaneck semiconductor ucits etf", "names no index — a bare theme is not a sleeve"),
        ("ishares msci global semiconductors ucits etf usd acc", "\"global\" alone is not a GEO token"),
        ("invesco technology s&p us select sector ucits etf acc", "…nor is \"s&p us select sector\""),
        // CROSSED: a second NARROW token disqualifies, exactly as in the other two sleeves
        ("fineco am msci world information technology sustainable select", "ESG-crossed is an ESG fund"),
        ("ishares s&p 500 health care sector ucits etf eur hedged (dist)", "currency-hedged is a wrapper"),
        ("xtrackers msci world information technology small cap ucits etf", "size-crossed claims two sleeves"),
        // NOT A SECTOR: the Nasdaq-100 is a broad growth index, deliberately absent from `SECTOR`
        ("invesco eqqq nasdaq-100 ucits etf", "nasdaq is not a sector token"),
        // REGIONAL: a single-country sector fund has no sleeve to complete it with
        ("ishares msci china health care ucits etf", "single-country x sector is two bets, no geography"),
    ] {
        assert_eq!(geo_tier_at(no, 0.0, false, true, 0, 0, 0), None, "{no}: {why}");
        assert_eq!(geo_tier_at(no, 0.35, true, true, 0, 0, 0), None, "{no}: {why} — with ALL THREE sleeves open");
    }
    // the sleeve is ADDITIVE: a plain broad tracker is untouched by the knob, at either setting.
    // Tier 3 matters most here — it is the tier `SECTOR_GEO` newly reaches into.
    for (plain, tier) in [
        ("state street spdr s&p 500 ucits etf usd acc", 3),
        ("xtrackers msci usa ucits etf 1c", 3),
        ("ishares core msci world ucits etf usd (acc)", 1),
    ] {
        assert_eq!(geo_tier_at(plain, 0.0, false, false, 0, 0, 0), Some(tier), "{plain}: shipped placement");
        assert_eq!(geo_tier_at(plain, 0.0, false, true, 0, 0, 0), Some(tier), "{plain}: …unmoved by the sector knob");
    }
    // (#222) the three GICS sectors the sleeve was short, on their REAL live names from the
    // 2026-09-03 pond. All five sit UNDER the AUM floor, so no row moves either way — what these pin
    // is the CLASSIFICATION the floor is currently masking, which is the whole point of fixing it now.
    for (fund, why) in [
        ("xtrackers msci world utilities ucits etf 1c", "XDWU.DE, 0.25%, EUR 851M"),
        ("xtrackers msci world consumer staples ucits etf 1c", "XDWS.L, 0.25%, EUR 828M"),
        ("xtrackers msci world materials ucits etf 1c", "XDWM.DE, 0.25%, EUR 633M"),
        ("xtrackers msci world consumer discretionary ucits etf 1c", "XDWC.L, 0.25%, EUR 330M"),
        ("franklin s&p 500 consumer discretionary ucits etf usd acc", "FTCD.DE, 0.09%, EUR 2M — tier 3"),
    ] {
        assert_eq!(geo_tier_at(fund, 0.0, false, true, 0, 0, 0), Some(SECTOR_TIER), "{why}: the sector sleeve claims it");
        assert_eq!(geo_tier_at(fund, 0.0, false, false, 0, 0, 0), None,
            "{why}: …and with the knob OFF it is refused outright — before (#222) this read a GEOGRAPHIC sleeve");
        assert_eq!(geo_tier_at(fund, 0.35, true, false, 0, 0, 0), None, "{why}: neither OTHER sleeve opens this one");
    }
    // (#222) THE ONE ROW THIS ROUND ACTUALLY MOVES, and the probe could not see it. iShares spells
    // its S&P 500 sector suite "<Sector> Sector", so before (#222) `narrow_hit` returned the BARE
    // word "sector" for this fund — `SECTOR_OK`'s documented refusal, "a fund whose FIRST token is
    // the bare word sector has not named a sector". Correct for a fund that names none; wrong here,
    // because it names Utilities and only the missing token stopped it matching first. Adding
    // "utilit" AHEAD of "sector" in [`NARROW`] makes it the first token, `SECTOR_OK` then clears the
    // co-occurring "sector", and the sleeve claims it — the same path its four already-listed
    // siblings (IITU/IUHC/UIFS/IESU) take. Live 2026-09-03: 2B7A.DE, 0.15%, EUR 1.2B, IE, 9.4y.
    // It takes the fifth sector slot from XDWI.L (Xtrackers MSCI World Industrials, 0.25%, EUR 1.2B)
    // on the sleeve's OWN cheapest-TER order, untouched by this round.
    assert_eq!(geo_tier_at("ishares s&p 500 utilities sector ucits etf usd (acc)", 0.0, false, true, 0, 0, 0), Some(SECTOR_TIER),
        "2B7A.DE: \"utilit\" must precede \"sector\" in NARROW or SECTOR_OK never gets the chance");
    assert_eq!(geo_tier_at("ishares s&p 500 utilities sector ucits etf usd (acc)", 0.0, false, false, 0, 0, 0), None,
        "2B7A.DE: …and the sector knob is still what admits it — off means refused");
    // the guard that keeps the line above honest: a fund naming NO sector still dies on the bare
    // word, which is the whole reason `SECTOR_OK` is a separate list from [`SECTOR`].
    assert_eq!(geo_tier_at("invesco technology s&p us select sector ucits etf acc", 0.0, false, true, 0, 0, 0), None,
        "a bare \"sector\" token still names no family — (#218)'s rule survives (#222)");

    // the EUROPE half of the same two suites has no sleeve at all: `SECTOR_GEO` stops at tier 3, so
    // region x sector stays two bets wearing the name of one. Each of these read Some(5) before (#222).
    for (no, why) in [
        ("state street spdr msci europe utilities ucits etf", "STUX.SW, EUR 730M"),
        ("state street spdr msci europe consumer staples ucits etf", "CSTP.L, EUR 150M"),
        ("state street spdr msci europe consumer discretionary ucits etf", "STR.PA, EUR 114M"),
        ("state street spdr msci europe materials ucits etf", "SPYP.DE, EUR 103M"),
        ("xtrackers msci europe utilities ucits etf 1c", "XS6R.L, EUR 80M"),
    ] {
        assert_eq!(geo_tier_at(no, 0.35, true, true, 0, 0, 0), None, "{no}: {why} — region x sector, with ALL THREE sleeves open");
    }
    // (#276) the SUPERSECTOR spellings, which the block above could not catch because STOXX does not
    // name its slices the way GICS does. SC0U.DE is the one that was PRINTING — it held a Europe
    // sleeve slot when this shipped — and XUFB.L is the same defect one tier up, in the US sleeve.
    for (no, why) in [
        ("invesco stoxx europe 600 optimised banks ucits etf", "SC0U.DE, EUR 630M — WAS PRINTING in the Europe sleeve"),
        ("ishares stoxx europe 600 banks ucits etf (de)", "EXV1.DE — `financ` never matched \"banks\""),
        ("multi units luxembourg - amundi stoxx europe 600 insurance ucits etf acc", "INS.MI"),
        ("ishares stoxx europe 600 basic resources ucits etf (de)", "EXV6.DE"),
        ("ishares stoxx europe 600 automobiles & parts ucits etf (de) eur acc", "SAOT.AS"),
        ("xtrackers ftse developed europe real estate ucits etf 1c", "XDER.L — reachable only since (#274) read its `1C`"),
        ("xtrackers ftse developed europe ex uk real estate ucits etf 1c", "XREA.DE"),
    ] {
        assert_eq!(geo_tier_at(no, 0.35, true, true, 0, 0, 0), None, "{no}: {why} — a sector bet in a geographic sleeve, with ALL THREE sleeves open");
    }
    // (#276) THE OTHER HALF, and the reason these five go into [`SECTOR`] as well as [`NARROW`]:
    // a US or WORLD fund in one of the new families is REROUTED to the sector sleeve, not refused.
    // XUFB.L is tier 3, `SECTOR_GEO` holds 3, so it leaves the broad US sleeve — where it was a
    // one-industry bet among whole-market trackers — and lands where a concentrated bet belongs.
    // The Europe names above get no such landing because tier 5 is not in `SECTOR_GEO`, which is
    // the region x sector policy this round leaves exactly as (#236) ARM 2 left it.
    assert_eq!(geo_tier_at("xtrackers msci usa banks ucits etf 1d", 0.35, true, true, 0, 0, 0), Some(SECTOR_TIER),
        "XUFB.L: a US supersector fund belongs to the sector sleeve, not the US one");
    assert_eq!(geo_tier_at("xtrackers msci usa banks ucits etf 1d", 0.35, true, false, 0, 0, 0), None,
        "XUFB.L: …and with the sector sleeve off it is refused outright, never returned to tier 3");

    // (#276)/(#227) THE OVER-MATCH GUARD, and the reason the token is `banks` and never `bank`:
    // `hit()` is a bare `contains` while `hold_name_tokens` ships false, so the singular would evict
    // these on their ISSUER's name. If this ever reds, the token got looser, not smarter. The third
    // DZ listing, DZEU.DE "dz bank euro stoxx 50", is deliberately NOT pinned here: it carries no
    // `GEO` token at all ("euro stoxx 50" is not a geography this list spells) and so reads None for
    // a reason that has nothing to do with this token — it would pass the guard while proving it.
    for (yes, tier, why) in [
        ("dz bank msci world ucits etf", 1, "DZMW.DE — a plain developed-world tracker"),
        ("dz bank s&p 500 ucits etf", 3, "DZUS.DE — a plain S&P 500 tracker"),
    ] {
        assert_eq!(geo_tier_at(yes, 0.35, true, true, 0, 0, 0), Some(tier), "{yes}: {why} — `banks` must not match `bank`");
    }
    // (#222) the bond funds that carry a GEO token — the hole (#215)'s four pins could not reach,
    // because every one of those is geographically unspellable. These two are not, and `emerging`
    // walked them into an EQUITY sleeve.
    for (bond, why) in [
        ("vanguard usd emerging markets government bond ucits etf usd accumulation", "VDEA.L, EUR 754M — read tier 2 before (#222)"),
        ("xtrackers ii j.p. morgan usd emerging markets bond ucits etf 2c", "XUEB.L, EUR 73M — same token, same sleeve"),
    ] {
        assert_eq!(geo_tier_at(bond, 0.0, false, false, 0, 0, 0), None, "{why}: a bond fund must never reach a sleeve");
        assert_eq!(geo_tier_at(bond, 0.35, true, true, 0, 0, 0), None, "{why}: …nor with ALL THREE sleeves open");
    }
    // (#222) the currency-hedged share classes "hedged" cannot spell. A hedge is a wrapper on the
    // index, not the index, and it is the one NARROW token the sector sleeve is already documented
    // as enforcing (IUHE.AS) — so it must refuse these at every knob setting too.
    for (h, why) in [
        ("state street spdr msci world ucits etf eur h acc", "SPFH.DE, EUR 811M — read tier 1"),
        ("ubs core msci usa heur ucits etf eur acc", "UBUJ.DE, EUR 711M — read tier 3"),
        ("ubs core msci japan ucits etf heur acc", "UFMA.DE, EUR 247M — read tier 6"),
        ("ubs core s&p 500 ucits etf heur acc", "UEQD.DE, EUR 202M — read tier 3"),
        ("ubs core msci europe ucits etf heur acc", "EUEUA.MI, EUR 135M — read tier 5"),
    ] {
        assert_eq!(geo_tier_at(h, 0.35, true, true, 0, 0, 0), None, "{why}: a currency wrapper is not the index");
    }
    // ...and the mid-word accident " h acc" exists to refuse, in the (#215) " us equity" shape: a
    // Swiss share class is not a hedge, and only the LEADING SPACE tells the two apart.
    assert_eq!(geo_tier_at("ishares core msci world ucits etf ch acc", 0.0, false, false, 0, 0, 0), Some(1),
        "\"ch acc\" must not match \" h acc\" — drop the space and this reads None");

    // (#218) the family key, which is what makes the 3 slots hold 3 DIFFERENT sectors rather than
    // three technology wrappers — every one of these funds keys `msci world`/`s&p 500` on GEO alone.
    assert_eq!(sleeve_family_of("iShares S&P 500 Information Technology Sector UCITS ETF USD (Acc)"),
        Some("technolog"), "the FIRST narrow token is the sector, not the co-occurring \"sector\"");
    assert_eq!(sleeve_family_of("Xtrackers MSCI World Health Care UCITS ETF 1C"), Some("health"));
    assert_eq!(sleeve_family_of("Xtrackers MSCI World Financials UCITS ETF 1C"), Some("financ"));
    assert_eq!(sleeve_family_of("Xtrackers MSCI World Industrials UCITS ETF 1C"), Some("industrial"));
    assert_eq!(sleeve_family_of("Xtrackers MSCI World Energy UCITS ETF 1C"), Some("energy"));
    assert_ne!(
        sleeve_family_of("iShares S&P 500 Information Technology Sector UCITS ETF USD (Acc)"),
        sleeve_family_of("iShares S&P 500 Health Care Sector UCITS ETF USD (Acc)"),
        "two S&P 500 sector funds must NOT share a family, or one sector takes both slots",
    );

    // (#217) and the family key `(#214)`'s fill spends its slots on. Without this every world-factor
    // fund reports the SAME family (`msci world`) and one index could take all three slots.
    assert_eq!(sleeve_family_of("Xtrackers MSCI World Quality UCITS ETF 1C"), Some("quality"));
    assert_eq!(sleeve_family_of("Xtrackers MSCI World Value UCITS ETF 1C"), Some("value"));
    assert_eq!(sleeve_family_of("Invesco MSCI World Equal Weight UCITS ETF USD Accumulating"),
        Some("equal weight"), "one fund, one family — the sleeve fills on distinct indices");
    // (#228) THE REGRESSION PIN FOR THIS ROUND, and it is the same shape (#217) and (#227) each
    // needed: a fourth token buys a fourth ROW only if it also keys a fourth FAMILY. Collapse
    // "momentum" back into `msci world` and the sleeve spends its new slot on another wrapper of an
    // index it already prints — the exact failure (#197)'s invariant exists to forbid, and it would
    // happen silently with the table still printing four rows.
    assert_eq!(sleeve_family_of("Xtrackers MSCI World Momentum UCITS ETF 1C"), Some("momentum"));
    // (#236) FIVE now, and the pin is unchanged in shape on purpose: a fifth token buys a fifth ROW
    // only if it also keys a fifth FAMILY, and `hold_per_tier_factor` is set from this number.
    assert_eq!(sleeve_family_of("Xtrackers MSCI World Minimum Volatility UCITS ETF 1C"), Some("minimum vol"));
    assert_eq!(FACTOR.len(), 5, "(#236) five tokens, and the five families below are one each");
    let fac: std::collections::HashSet<_> = [
        "Xtrackers MSCI World Quality UCITS ETF 1C",
        "Xtrackers MSCI World Value UCITS ETF 1C",
        "Invesco MSCI World Equal Weight UCITS ETF USD Accumulating",
        "Xtrackers MSCI World Momentum UCITS ETF 1C",
        "Xtrackers MSCI World Minimum Volatility UCITS ETF 1C",
    ]
    .iter()
    .map(|n| sleeve_family_of(n))
    .collect();
    assert_eq!(fac.len(), 5, "(#236) the census's five clearing funds are FIVE families, not four");
    assert_eq!(sleeve_family_of("iShares Core MSCI World UCITS ETF USD (Acc)"), Some("msci world"),
        "a non-factor fund still keys on its GEO family, exactly as it did");
    // …and a fund whose narrow token is NOT a factor one falls THROUGH to the GEO family rather
    // than keying on its own token. This is what makes the match GUARD load-bearing: without it the
    // world small-cap sleeve would key on "small" and stop sharing a family space with anything.
    assert_eq!(sleeve_family_of("iShares MSCI World Small Cap UCITS ETF"), Some("msci world"),
        "a SIZE token is not a family key — only the FACTOR tokens are");
    assert_eq!(sleeve_family_of("Xtrackers MSCI World ESG UCITS ETF"), Some("msci world"),
        "nor is any other NARROW token");
    assert_eq!(sleeve_family_of("Berkshire Hathaway Inc."), None, "not a broad-index name at all");
    // (#214) the INDEX FAMILY behind a row — the same scan `geo_hit` runs, read for its token.
    assert_eq!(geo_family_of("State Street SPDR S&P 500 UCITS ETF USD Acc"), Some("s&p 500"));
    assert_eq!(geo_family_of("Xtrackers MSCI USA UCITS ETF 1C"), Some("msci usa"));
    assert_eq!(geo_family_of("Amundi Core MSCI USA UCITS ETF Acc"), Some("msci usa"),
        "the two sharing the US sleeve's slots 2 and 3 are ONE family — this is the whole finding");
    assert_eq!(geo_family_of("Amundi Prime All Country World UCITS ETF Acc"), Some("all country world"));
    assert_eq!(geo_family_of("iShares MSCI ACWI UCITS ETF USD Acc"), Some("acwi"),
        "ACWI and All Country World are the same INDEX under different tokens: the key is GEO's own \
         spelling, and that coarseness is why the fill re-orders instead of capping per family");
    // (#237) THIS PIN FLIPPED, AND THE FLIP IS THE FEATURE. It read `Some("ftse developed europe")`
    // and its own message said why that was wrong — "ex-UK is a DIFFERENT index sharing one token".
    // (#214) recorded the cost, (#237) paid it: the ex-UK spelling is now its own GEO token at the
    // SAME tier, so the Europe sleeve counts the four families the pond actually holds instead of
    // three. The coarseness that remains is real and still documented two assertions above — ACWI
    // and All Country World are still one index under two tokens, in the other direction.
    assert_eq!(geo_family_of("Vanguard FTSE Developed Europe ex UK UCITS ETF EUR"),
        Some("ftse developed europe ex uk"),
        "(#237) ex-UK is a DIFFERENT index and now carries a DIFFERENT token");
    assert_eq!(geo_family_of("Berkshire Hathaway Inc."), None, "not a broad-index name at all");
    // non-negotiable #4: family and tier are ONE scan, so they cannot disagree about what fired.
    for (name, tier) in [
        ("State Street SPDR S&P 500 UCITS ETF USD Acc", 3u8),
        ("iShares Core MSCI EM IMI UCITS ETF USD (Acc)", 2),
        ("iShares VII PLC - iShares Core MSCI Pac ex-Jpn ETF USD Acc", 7),
    ] {
        let fam = geo_family_of(name).expect("a broad-index name has a family");
        assert_eq!(geo_hit(&name.to_lowercase()), Some(tier), "{name}");
        assert_eq!(GEO.iter().find(|(t, _)| *t == fam).map(|(_, t)| *t), Some(tier),
            "{name}: family {fam} must carry the SAME tier geo_hit reports");
    }

    // (#214) the fill order. OFF is the identity, and that is non-negotiable #1 in one line.
    const E: u8 = 5; // Europe, so the pairs read like the sleeve they came from
    let europe = [(E, Some("ftse developed europe")), (E, Some("ftse developed europe")),
                  (E, Some("msci europe")), (E, Some("stoxx europe 600"))];
    assert_eq!(family_first_order(&europe, false), vec![0, 1, 2, 3], "off -> untouched order");
    assert_eq!(family_first_order(&europe, true), vec![0, 2, 3, 1],
        "on -> one of each family first; the SECOND ftse row is what a cap of 3 now drops, and \
         stoxx europe 600 is the family the live Europe sleeve was hiding");
    // it RE-ORDERS and never drops: always a permutation, whatever the input
    for on in [false, true] {
        let mut sorted = family_first_order(&europe, on);
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3], "on={on}: every candidate survives the reorder");
    }
    assert_eq!(family_first_order(&[], true), Vec::<usize>::new(), "an empty sleeve is not a loop");
    assert_eq!(family_first_order(&[(E, Some("acwi"))], true), vec![0], "one candidate, one slot");
    assert_eq!(
        family_first_order(&[(3, Some("s&p 500")), (3, Some("msci usa")), (3, Some("crsp us total market"))], true),
        vec![0, 1, 2],
        "all families distinct -> already family-first, so the order must not move"
    );
    assert_eq!(
        family_first_order(&[(3, Some("msci usa")), (3, Some("msci usa")), (3, Some("msci usa"))], true),
        vec![0, 1, 2],
        "one family -> nothing to interleave, and the TER order inside it is preserved"
    );
    assert_eq!(
        family_first_order(&[(E, Some("a")), (E, Some("a")), (E, Some("a")), (E, Some("b"))], true),
        vec![0, 3, 1, 2],
        "the one unshown family jumps the queue once; the rest keep their ranking"
    );
    assert_eq!(family_first_order(&[(E, None), (E, None), (E, Some("acwi"))], true), vec![0, 2, 1],
        "no GEO token = one shared key: two unspellable names are not two families");
    // (#214) the US sleeve in its live TER order, and the reason this is ONE pass, not a full
    // round-robin. A round-robin puts the SECOND s&p 500 ahead of the second msci usa merely
    // because `s&p 500` appeared first — the 2026-09-02 probe did exactly that, swapping WEBH.DE
    // (0.03%) out for SP5AU.SW while BOTH families were already shown. Nothing is gained by it.
    assert_eq!(
        family_first_order(
            &[(3, Some("s&p 500")), (3, Some("msci usa")), (3, Some("msci usa")), (3, Some("s&p 500"))], true),
        vec![0, 1, 2, 3],
        "both families shown by slot 2, so slots 3+ fall back to the sleeve's own ranking"
    );
    // (#214) TIERS ARE THE UNIT. The sleeves must stay grouped and in order — `print_hold_core`
    // walks this list expecting breadth-major runs — and the same token in two sleeves is two
    // families, because the question is whether THIS sleeve already shows that index.
    assert_eq!(
        family_first_order(
            &[(0, Some("acwi")), (0, Some("acwi")), (0, Some("all country world")),
              (3, Some("msci usa")), (3, Some("msci usa")), (3, Some("s&p 500"))], true),
        vec![0, 2, 1, 3, 5, 4],
        "each tier re-orders inside itself; no row crosses a sleeve boundary"
    );
    assert_eq!(
        family_first_order(&[(0, Some("acwi")), (3, Some("acwi"))], true), vec![0, 1],
        "one token, two sleeves -> both are firsts: tier 3 showing `acwi` says nothing about tier 0"
    );
    // an out-of-order input is sorted BACK into tier order rather than trusted — the caller's list
    // is breadth-major today, and this keeps that a fact rather than an assumption
    assert_eq!(family_first_order(&[(3, Some("msci usa")), (0, Some("acwi"))], true), vec![1, 0],
        "tier is the primary key, so a mis-sorted caller cannot smuggle a sleeve out of place");
    // the blocking token must be a SIZE one — the sleeve rehabilitates market cap, not sectors
    assert_eq!(size_sleeve_tier("xtrackers msci world health care ucits etf", "health", 0.35), None);

    // (#202) and the ceiling each sleeve is judged against — SIZE_TIER alone gets the sleeve's cap
    assert_eq!(ter_cap_for(SIZE_TIER, 0.35, 0.25), 0.35);
    assert_eq!(ter_cap_for(0, 0.35, 0.25), 0.25, "all-world keeps the shared cap");
    assert_eq!(ter_cap_for(1, 0.35, 0.25), 0.25, "developed keeps the shared cap");

    // (#207) the all-world sleeve's own row cap, and the two halves that make it safe: 0 inherits
    // (non-negotiable #1, the shipped lane), and the override reaches tier 0 and nothing else.
    assert_eq!(tier_cap(0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0), 3, "0 = no override, inherit the shared cap");
    assert_eq!(tier_cap(0, 3, 5, 0, 0, 0, 0, 0, 0, 0, 0), 5, "…and tier 0 takes it when set");
    assert_eq!(tier_cap(1, 3, 5, 0, 0, 0, 0, 0, 0, 0, 0), 3, "developed is untouched");
    // (#239) `HOLD_TIERS - 1` is the NASDAQ sleeve now, not COUNTRY — the constant moved under this
    // line when the thirteenth tier was appended. What it asserts is unchanged (the all-world
    // override reaches tier 0 and nothing else); the sleeve it happens to name is pinned by symbol
    // AND by literal below, which is why this line is allowed to stay relative.
    assert_eq!(tier_cap(HOLD_TIERS - 1, 3, 5, 0, 0, 0, 0, 0, 0, 0, 0), 3, "…and so is the last sleeve");
    // (#220) the SECTOR override, pinned on the LITERAL tier as well as the symbolic one: the arm
    // is `tier == SECTOR_TIER`, and a mutation that rewrites that constant moves a symbolic
    // assertion with it. 10 is the literal `SECTOR_TIER` this ladder ships.
    assert_eq!(tier_cap(SECTOR_TIER as usize, 3, 0, 0, 0, 0, 0, 0, 5, 0, 0), 5, "(#220) the sector sleeve takes its own cap");
    assert_eq!(tier_cap(10, 3, 0, 0, 0, 0, 0, 0, 5, 0, 0), 5, "…and it is tier 10 that does so, spelled as a literal");
    assert_eq!(tier_cap(SECTOR_TIER as usize, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0), 3, "0 = no override, inherit the shared cap");
    assert_eq!(tier_cap(FACTOR_TIER as usize, 3, 0, 0, 0, 0, 0, 0, 5, 0, 0), 3, "the sleeve above it is untouched");
    // (#228) the FACTOR override, pinned on the literal tier as well as the symbolic one for
    // (#220)'s stated reason — 9 is the literal `FACTOR_TIER` this ladder ships, and a mutation
    // rewriting that constant would drag a purely symbolic assertion along with it.
    assert_eq!(tier_cap(FACTOR_TIER as usize, 3, 0, 0, 0, 0, 0, 4, 0, 0, 0), 4, "(#228) the factor sleeve takes its own cap");
    assert_eq!(tier_cap(9, 3, 0, 0, 0, 0, 0, 4, 0, 0, 0), 4, "…and it is tier 9 that does so, spelled as a literal");
    assert_eq!(tier_cap(FACTOR_TIER as usize, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0), 3, "0 = no override, inherit the shared cap");
    assert_eq!(tier_cap(SIZE_TIER as usize, 3, 0, 0, 0, 0, 0, 4, 0, 0, 0), 3, "the sleeve above IT is untouched too");
    // (#230) the SIZE override, pinned on the literal tier as well as the symbolic one for (#220)'s
    // stated reason — 8 is the literal `SIZE_TIER` this ladder ships, and a mutation rewriting that
    // constant would drag a purely symbolic assertion along with it.
    assert_eq!(tier_cap(SIZE_TIER as usize, 3, 0, 0, 0, 0, 4, 0, 0, 0, 0), 4, "(#230) the small-cap sleeve takes its own cap");
    assert_eq!(tier_cap(8, 3, 0, 0, 0, 0, 4, 0, 0, 0, 0), 4, "…and it is tier 8 that does so, spelled as a literal");
    assert_eq!(tier_cap(SIZE_TIER as usize, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0), 3, "0 = no override, inherit the shared cap");
    assert_eq!(tier_cap(FACTOR_TIER as usize, 3, 0, 0, 0, 0, 4, 0, 0, 0, 0), 3, "the sleeve BELOW it is untouched");
    assert_eq!(tier_cap(7, 3, 0, 0, 0, 0, 4, 0, 0, 0, 0), 3, "…and the Asia-Pacific sleeve above it is too");
    assert_eq!(tier_cap(0, 3, 7, 0, 0, 0, 4, 0, 0, 0, 0), 7, "all-world keeps its precedence over the size override");
    assert_eq!(tier_cap(SECTOR_TIER as usize, 3, 0, 0, 0, 0, 0, 4, 0, 0, 0), 3, "…and so is the one below");
    assert_eq!(tier_cap(0, 3, 7, 0, 0, 0, 0, 4, 5, 9, 0), 7,
        "all-world keeps its precedence over ALL THREE later overrides");
    assert_eq!(tier_cap(0, 3, 7, 0, 0, 0, 0, 0, 5, 0, 0), 7, "all-world keeps its precedence over the sector override");
    assert_eq!(tier_cap(1, 3, 0, 0, 0, 0, 0, 0, 5, 0, 0), 3, "…and every ordinary sleeve still reads the shared cap");
    // (#227) the COUNTRY override, pinned the same two ways for the same reason — 11 is the literal
    // `COUNTRY_TIER` this ladder ships, and a mutation rewriting that constant would drag a purely
    // symbolic assertion along with it.
    assert_eq!(tier_cap(COUNTRY_TIER as usize, 3, 0, 0, 0, 0, 0, 0, 0, 7, 0), 7, "(#227) the country sleeve takes its own cap");
    assert_eq!(tier_cap(11, 3, 0, 0, 0, 0, 0, 0, 0, 7, 0), 7, "…and it is tier 11 that does so, spelled as a literal");
    assert_eq!(tier_cap(COUNTRY_TIER as usize, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0), 3, "0 = no override, inherit the shared cap");
    assert_eq!(tier_cap(SECTOR_TIER as usize, 3, 0, 0, 0, 0, 0, 0, 0, 7, 0), 3, "the sleeve above it is untouched");
    assert_eq!(tier_cap(0, 3, 7, 0, 0, 0, 0, 0, 5, 9, 0), 7, "all-world keeps its precedence over BOTH later overrides");
    // (#239) the NASDAQ override, pinned the same two ways for the same reason — 12 is the literal
    // `NASDAQ_TIER` this ladder ships, and a mutation rewriting that constant would drag a purely
    // symbolic assertion along with it.
    assert_eq!(tier_cap(NASDAQ_TIER as usize, 3, 0, 0, 0, 0, 0, 0, 0, 0, 1), 1, "(#239) the Nasdaq-100 sleeve takes its own cap");
    assert_eq!(tier_cap(12, 3, 0, 0, 0, 0, 0, 0, 0, 0, 1), 1, "…and it is tier 12 that does so, spelled as a literal");
    assert_eq!(tier_cap(NASDAQ_TIER as usize, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0), 3, "0 = no override, inherit the shared cap");
    assert_eq!(tier_cap(COUNTRY_TIER as usize, 3, 0, 0, 0, 0, 0, 0, 0, 0, 1), 3, "the sleeve above it is untouched");
    assert_eq!(tier_cap(0, 3, 7, 0, 0, 0, 0, 0, 5, 9, 1), 7, "all-world keeps its precedence over ALL THREE trailing overrides");

    // (#231) the US sleeve's own cap. Tier 3 has no named constant — the geographic rungs are
    // positions in `hold_breadth_tier`'s ladder — so the literal is the ONLY spelling, which makes
    // the neighbour pins below the whole guard against an off-by-one in the arm.
    assert_eq!(tier_cap(3, 3, 0, 0, 4, 0, 0, 0, 0, 0, 0), 4, "(#231) the US sleeve takes its own cap");
    assert_eq!(tier_cap(3, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0), 3, "0 = no override, inherit the shared cap");
    assert_eq!(tier_cap(2, 3, 0, 0, 4, 0, 0, 0, 0, 0, 0), 3, "the emerging sleeve above it is untouched");
    assert_eq!(tier_cap(4, 3, 0, 0, 4, 0, 0, 0, 0, 0, 0), 3, "…and the ex-US sleeve below it is too");
    assert_eq!(tier_cap(0, 3, 7, 0, 4, 0, 0, 0, 0, 0, 0), 7, "all-world keeps its precedence over the US override");
    assert_eq!(tier_cap(SIZE_TIER as usize, 3, 0, 0, 4, 0, 4, 0, 0, 0, 0), 4,
        "…and the US override does not leak into the small-cap sleeve, which reads its own");
    // (#237) the SIXTH per-sleeve override, spelled against the literal tier 5 for the reason tiers
    // 0 and 3 are: the geographic rungs have no named constant. Its neighbours on BOTH sides are
    // pinned, because a mutant flipping `==` to `>=` or shifting the literal is caught only there.
    assert_eq!(tier_cap(5, 3, 0, 0, 0, 4, 0, 0, 0, 0, 0), 4, "(#237) the Europe sleeve takes its own cap");
    assert_eq!(tier_cap(5, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0), 3, "0 = no override, inherit the shared cap");
    assert_eq!(tier_cap(4, 3, 0, 0, 0, 4, 0, 0, 0, 0, 0), 3, "the ex-US sleeve above it is untouched");
    assert_eq!(tier_cap(6, 3, 0, 0, 0, 4, 0, 0, 0, 0, 0), 3, "…and the Japan sleeve below it is too");
    assert_eq!(tier_cap(0, 3, 7, 0, 0, 4, 0, 0, 0, 0, 0), 7, "all-world keeps its precedence over the Europe override");
    assert_eq!(tier_cap(3, 3, 0, 0, 4, 9, 0, 0, 0, 0, 0), 4, "…and the US override still answers for its own rung");
    // (#237) THE TOKEN AND THE CAP ARE ONE CHANGE, and this is the half that says why. `hit` is a
    // bare `contains` and `geo_hit` takes the FIRST match, so before this round BOTH funds keyed the
    // same family and the sleeve counted three where the pond holds four.
    assert_eq!(geo_family_of("Vanguard FTSE Developed Europe ex UK UCITS ETF"),
        Some("ftse developed europe ex uk"), "(#237) the ex-UK spelling is its own family");
    assert_eq!(geo_family_of("Vanguard FTSE Developed Europe UCITS ETF"),
        Some("ftse developed europe"), "…and the plain one is untouched, which is why order matters");
    assert_eq!(geo_tier_at("vanguard ftse developed europe ex uk ucits etf", 0.0, false, false, 0, 0, 0),
        Some(5), "(#237) …and BOTH tokens sit at tier 5, so the added reach cannot misfile");
    // (#238) THE SAME DEFECT ONE SLEEVE DOWN, and the pins carry the whole argument because the
    // TABLE DOES NOT MOVE. Each of the four tier-2 keys is pinned to a fund the live pond actually
    // holds, so a reorder of the block reddens here rather than silently re-merging two indices.
    assert_eq!(geo_family_of("Vanguard FTSE Emerging Markets UCITS ETF USD Accumulation"),
        Some("ftse emerging"), "(#238) FTSE Emerging is its own index — Korea sits in DEVELOPED there");
    assert_eq!(geo_family_of("iShares Core MSCI EM IMI UCITS ETF USD (Acc)"),
        Some("em imi"), "(#238) …and IMI is large+mid+SMALL, the universe argument (#207) made for ACWI IMI");
    assert_eq!(geo_family_of("HSBC MSCI Emerging Markets UCITS ETF USD Acc"),
        Some("emerging"), "…while the parent index is untouched, which is why order matters");
    assert_eq!(geo_family_of("iShares MSCI EM UCITS ETF USD (Acc)"),
        Some("msci em "), "…and so is its SHORT SPELLING, which is why the cap stays 3 and not 4");
    // ALL FOUR SIT AT TIER 2, so per (#234) the added reach cannot misfile.
    for n in ["vanguard ftse emerging markets ucits etf usd accumulation",
              "ishares core msci em imi ucits etf usd (acc)",
              "hsbc msci emerging markets ucits etf usd acc",
              "ishares msci em ucits etf usd (acc)"] {
        assert_eq!(geo_tier_at(n, 0.0, false, false, 0, 0, 0), Some(2),
            "(#238) every tier-2 key stays at tier 2 — the added reach cannot misfile");
    }
    // (#211)'s trailing-space guard is what the new tokens must not break: MSCI EMU is a EUROZONE
    // fund and belongs to the single-country sleeve, never to emerging.
    assert_eq!(geo_family_of("UBS Core MSCI EMU UCITS ETF EUR acc"), None,
        "(#238) MSCI EMU is still no emerging family — (#211)'s trailing space survives the split");
    assert_eq!(geo_tier_at("ubs core msci emu ucits etf eur acc", 0.0, false, false, 9, 0, 0), Some(COUNTRY_TIER),
        "…and it still files as SINGLE-COUNTRY, which deleting `msci em ` would have broken");
    // (#281) THE GEO BLIND SPOT, THREE TOKENS. A census of the funds carrying NO geography token
    // while clearing every other leg found 47 ETFs, and three sleeves with free slots underneath
    // them: Asia-Pacific held 1 index family against a cap of 6, Japan 3 against 6. These pins are
    // the ordering argument — (#222)/(#276) in one line, a narrow spelling must be tested BEFORE
    // the broad one or the broad one swallows it.
    //
    // The Asia pair is a CORRECTNESS fix before it is an admission. "Vanguard FTSE Developed Asia
    // Pacific ex Japan" contains "ftse developed", so it never sat in the blind spot at all — it
    // was filing into the DEVELOPED sleeve, a regional Asia bet wearing the label of a global one.
    // Exactly (#222)'s "Xtrackers MSCI World Utilities" defect, and the same remedy.
    assert_eq!(geo_family_of("Vanguard FTSE Developed Asia Pacific ex Japan UCITS ETF USD Accumulation"),
        Some("asia pacific ex japan"), "(#281) the ex-Japan region wins over the `ftse developed` it contains");
    assert_eq!(geo_tier_at("vanguard ftse developed asia pacific ex japan ucits etf usd accumulation", 0.0, false, false, 0, 0, 0),
        Some(7), "(#281) …and it files ASIA-PACIFIC, not DEVELOPED — the regional bet keeps its own sleeve");
    assert_eq!(geo_family_of("UBS MSCI AC Asia ex Japan SF UCITS ETF USD acc"),
        Some("asia ex japan"), "(#281) AC Asia ex Japan adds emerging Asia — not the developed-only MSCI Pacific");
    assert_eq!(geo_tier_at("ubs msci ac asia ex japan sf ucits etf usd acc", 0.0, false, false, 0, 0, 0),
        Some(7), "…and both Asia spellings sit at tier 7, so the added reach cannot misfile");
    // THE GUARD THAT MUST NOT MOVE: the plain developed-world fund still answers tier 1. If a
    // future edit widened either Asia token to a bare `asia` or dropped the `ex japan`, this is
    // what reddens.
    assert_eq!(geo_tier_at("vanguard ftse developed world ucits etf usd accumulation", 0.0, false, false, 0, 0, 0),
        Some(1), "(#281) the broad developed sleeve is untouched — the Asia tokens took only their own funds");
    // (#281) JAPAN'S FOURTH UNIVERSE, and (#243)'s block above is the precedent. Amundi's Prime
    // range tracks Solactive GBS Japan, which is neither MSCI nor FTSE nor TOPIX, and PRAJ.DE is
    // the CHEAPEST Japan fund in the pond at 0.05%. `prime global` already ships at tier 1, so the
    // spelling is the table's own. A bare `japan` is REFUSED for (#227)'s reason — it would
    // over-match every "ex Japan" name in the pond, which is the whole Asia block above.
    assert_eq!(geo_family_of("Amundi Index Solutions - Amundi Prime Japan UCITS ETF DR"),
        Some("prime japan"), "(#281) Solactive GBS Japan is a fourth universe, not an `msci japan` wrapper");
    assert_eq!(geo_tier_at("amundi index solutions - amundi prime japan ucits etf dr", 0.0, false, false, 0, 0, 0),
        Some(6), "…and it files JAPAN, beside the three universes (#243) pinned");
    assert_eq!(geo_family_of("iShares Core MSCI Japan IMI UCITS ETF USD (Acc)"),
        Some("japan imi"), "(#281) …while (#243)'s IMI key is untouched — `prime japan` went in ABOVE `msci japan`, not through it");
    assert_eq!(GEO.len(), 40, "(#282) one more token; the length is pinned so a silent edit cannot pass");
    // (#281) EUROZONE IS A COUNTRY-SLEEVE BLOC, NOT BROAD EUROPE, and that placement is
    // non-negotiable #4: `msci emu` already names this bloc in COUNTRY, so a second home for it
    // would be two definitions of one exposure. The eurozone excludes the UK, Switzerland and the
    // Nordics, so filing it at tier 5 beside "MSCI Europe" would let a currency-bloc bet stand in
    // for the continent.
    assert_eq!(geo_tier_at("vanguard ftse eurozone ucits etf eur acc", 0.0, false, false, 11, 0, 0),
        Some(COUNTRY_TIER), "(#281) FTSE Eurozone files SINGLE-COUNTRY beside MSCI EMU, never broad Europe");
    assert_eq!(geo_tier_at("amundi index solutions - amundi prime eurozone ucits etf dr", 0.0, false, false, 11, 0, 0),
        Some(COUNTRY_TIER), "…and so does Amundi's Solactive-tracked spelling of the same bloc");
    // THE GUARD: broad Europe still answers tier 5. "eurozone" does not contain "europe", so the
    // two vocabularies cannot collide — this pin is what proves it stays that way.
    assert_eq!(geo_tier_at("ishares core msci europe ucits etf eur (acc)", 0.0, false, false, 11, 0, 0),
        Some(5), "(#281) MSCI Europe is still broad Europe — the eurozone tokens took only their own bloc");
    // (#282) TAIWAN — the only genuinely absent country the census had left, and a re-measurement
    // rather than a re-litigation: (#227) recorded the spelling as reaching nothing, and (#234)
    // shipped `cac 40` and `" spi "` on exactly this evidence after re-probing the changed pond.
    assert_eq!(geo_tier_at("franklin ftse taiwan ucits etf", 0.0, false, false, 12, 0, 0),
        Some(COUNTRY_TIER), "(#282) FLXT.L (EUR 1.0B, 0.19%) files SINGLE-COUNTRY");
    // THE GUARD: the bare word is safe because every "taiwan" name in the pond is equity, and the
    // leveraged ones die on NARROW before any sleeve sees them. If `leverage` or `daily` were ever
    // dropped from NARROW, this is what reddens rather than a 3x ETP reaching a country sleeve.
    assert!(narrow_hit("leverage shares 3x long taiwan etp securities").is_some(),
        "(#282) a leveraged Taiwan ETP is refused BEFORE the country sleeve can admit it");
    // …and (#283) SWITZERLAND IS NOW SPELLED TWICE. (#234) declined `switzerland` and (#282) kept
    // the refusal, both resting on a family key that "keys off the matched token" — the mechanism
    // (#272) REPLACED with the benchmark index. Under today's key SPI and MSCI Switzerland 20/35
    // are two families, so the second spelling ADDS a row instead of doubling one. The TER gap and
    // the capped-subset argument survive untouched and are arguments about RANK, which the sort
    // settles on its own: the cheaper SPI fund keeps its slot on the line below.
    assert_eq!(geo_tier_at("ubs msci switzerland 20/35 ucits etf chf acc", 0.0, false, false, 12, 0, 0),
        Some(COUNTRY_TIER), "(#283) SW2CHB.SW (EUR 2.64B, 0.20%) files SINGLE-COUNTRY");
    assert_eq!(geo_tier_at("ubs core spi etf chf acc", 0.0, false, false, 12, 0, 0),
        Some(COUNTRY_TIER), "…while SPIA.SW KEEPS the Swiss slot it won on 0.09% and whole-market breadth");
    // THE GUARD, and the whole basis of the flip: the two Swiss funds must stay DISTINCT families.
    // If they ever merge, the sleeve counts one family where the pond holds two, and the cap raise
    // shipped beside this token would be admitting a wrapper instead of seating an index. Same pin
    // (#282) put on the two North America spellings, for the same reason.
    //
    // KEYED THROUGH `sleeve_family_of` AND NOT `geo_family_of`, which is where (#282)'s North
    // America pin reads because BOTH its tokens are GEO. A single-country fund carries no GEO token
    // at all, so `geo_family_of` answers None for BOTH funds here and an `assert_ne!` on it would be
    // vacuously false — caught by this very assertion reddening before it was written correctly.
    // The COUNTRY arm (#227) added to `sleeve_family_of` is the one that keys this sleeve.
    assert_ne!(sleeve_family_of("ubs msci switzerland 20/35 ucits etf chf acc"),
        sleeve_family_of("ubs core spi etf chf acc"),
        "(#283) MSCI Switzerland 20/35 and the SPI are two families — and why both print");
    // …and the LIVE lane keys on the BENCHMARK INDEX ((#272), `hold_family_key_benchmark`), with the
    // token above as its fallback. The two indices differ under BOTH keys, which is what makes the
    // (#234) mechanism this round overturned inapplicable either way.
    assert_eq!(sleeve_family_of("ubs msci switzerland 20/35 ucits etf chf acc"), Some("switzerland"),
        "(#283) the new token is what keys the 20/35 fund");
    assert_eq!(sleeve_family_of("ubs core spi etf chf acc"), Some(" spi "),
        "(#283) …and SPIA.SW still keys on the delimited spelling (#234) shipped");
    // A BARE `eurozone` TOKEN IS MEASURED-REFUSED. The pond holds 56 names containing it and 10
    // survive NARROW, but six of those ten are not broad equity: two BNP Paribas Easy FTSE
    // EPRA/NAREIT Eurozone Capped (REITs), Deka Eurozone Rendite Plus 1-10 (bonds), two First Trust
    // Eurozone AlphaDEX (factor) and WisdomTree Eurozone Efficient Core (equity plus treasury
    // futures). Nothing downstream re-checks that an admitted fund is broad equity, so the bare
    // token would seat a bond fund in an equity sleeve. Naming the two index families instead is
    // (#227)'s bare-token rule applied to a word rather than a country.
    // (#243) JAPAN'S THIRD UNIVERSE — (#238)'s emerging block above, one sleeve over. GEO carried
    // three Japan spellings but only TWO family keys over three universes, because "iShares Core
    // MSCI Japan IMI" contains "msci japan" and merged into the plain wrapper's family. The shipped
    // table already prints the three right rows (VJPA.DE, IJPA.L, JPJY.PA) — by TER LUCK, because
    // best-of-`msci japan` happens to be the IMI fund. These pins make it structural: a TER move
    // promoting DBXJ.DE or LCJP.L reddens here instead of silently dropping the IMI universe.
    assert_eq!(geo_family_of("iShares Core MSCI Japan IMI UCITS ETF USD (Acc)"),
        Some("japan imi"), "(#243) IMI is large+mid+SMALL — (#207)'s ACWI IMI argument, verbatim");
    assert_eq!(geo_family_of("State Street SPDR MSCI Japan UCITS ETF"),
        Some("msci japan"), "…while the parent index is untouched, which is why order matters");
    assert_eq!(geo_family_of("Vanguard FTSE Japan UCITS ETF USD Accumulation"),
        Some("ftse japan"), "…and the third family is the one that was never in doubt");
    for n in ["ishares core msci japan imi ucits etf usd (acc)",
              "state street spdr msci japan ucits etf",
              "vanguard ftse japan ucits etf usd accumulation"] {
        assert_eq!(geo_tier_at(n, 0.0, false, false, 0, 0, 0), Some(6),
            "(#243) all three Japan universes stay at tier 6 — the added reach cannot misfile");
    }
    // (#243) THE SIX ABBREVIATION TOKENS, each pinned to the live fund that measured it. EVERY
    // SLEEVE IS SWITCHED ON below — size, factor, sector, country, nasdaq — and that is the STRONG
    // form of the NARROW block's claim: none of the six appears in `SIZE`, `FACTOR`, `SECTOR` or
    // the Nasdaq token, so no rescue exists and the refusal cannot be an artifact of a sleeve
    // being off. The `narrow_hit` half is the ordering pin — appending is what keeps each token
    // FIRST on its own fund without preempting an incumbent's verdict.
    for (n, tok) in [
        ("state street spdr msci all country world eur hdg ucits etf (acc)", "hdg"),
        ("ishares vii plc -ishares core msci emu ucits etf usd hdg acc", "hdg"),
        ("bnp paribas easy msci usa min te ucits etf cap", "min te"),
        ("bnp paribas easy msci europe min te ucits etf cap", "min te"),
        ("bnp paribas easy msci emu min te ucits etf – eur", "min te"),
        ("state street spdr s&p 500 leaders ucits etf", "leaders"),
        ("ishares us equity enhanced active ucits etf usd (acc)", "enhanced"),
        ("state street spdr s&p 500 ucits etf eur acc h", " acc h"),
        ("bnp paribas easy s&p 500 ucits etf eur h", " eur h"),
    ] {
        assert_eq!(narrow_hit(n), Some(tok),
            "(#243) each token is the FIRST hit on its fund — appending is what keeps that true");
        assert_eq!(geo_tier_at(n, 99.0, true, true, 9, 1, 0), None,
            "(#243) …and NO tilt sleeve rescues it, so the fund leaves the CORE lane outright");
    }
    // (#243) …and XDEV.DE is why NARROW stays NAME-based. Its BENCHMARK is `msci world enhanced
    // value index`, so matching these tokens against the benchmark — the obvious structural fix —
    // would refuse a legitimate FACTOR row seated by (#228). The name says "value" and nothing else.
    assert_eq!(narrow_hit("xtrackers msci world value ucits etf 1c"), Some("value"),
        "(#243) `enhanced` lives only in the benchmark, and NARROW never reads the benchmark");
    assert_eq!(NARROW.len(), 66, "(#276) five supersector tokens; the length is pinned so a silent edit cannot pass");
    assert_eq!(SECTOR.len(), 18, "(#276) …and the same five in SECTOR, so the two lists cannot drift apart");
    // (#244) THE FIVE GEARING/OVERLAY TOKENS, each pinned to the live fund that measured it, with
    // EVERY SLEEVE SWITCHED ON. That is the strong form: none of the five appears in `SIZE`,
    // `FACTOR`, `SECTOR` or the Nasdaq token, so no rescue arm can claim them back and the refusal
    // is not an artifact of a sleeve being off. CL2.PA is the one that mattered — it reached the US
    // BROAD sleeve and was refused by TER alone, at 0.50% against a 0.25% cap that a cheaper
    // wrapper would have walked straight through.
    for (n, tok) in [
        ("amundi msci usa daily (2x) leveraged ucits etf acc", "leverage"),
        ("l&g dax daily 2x long ucits etf", "daily"),
        ("wisdomtree emerging markets 3x daily short", "daily"),
        ("leverage shares -3x short china etp securities", "leverage"),
        ("global x s&p 500 covered call ucits etf inc", "covered call"),
        ("global x s&p 500 annual buffer ucits etf", "buffer"),
        ("ubs us equity defensive put write sf ucits etf usd acc", "put write"),
    ] {
        assert_eq!(narrow_hit(n), Some(tok),
            "(#244) each token is the FIRST hit on its fund — appending is what keeps that true");
        assert_eq!(geo_tier_at(n, 99.0, true, true, 9, 1, 0), None,
            "(#244) …and NO tilt sleeve rescues it, so the geared fund leaves the CORE lane outright");
    }
    // (#244) …and the AIRTIGHTNESS claim the append is chosen for, which a sleeve-scoped list could
    // never make. A geared fund whose name ALSO carries an earlier narrow token matches that token
    // first and reaches its rescue arm — where the arm's own "no OTHER narrow token" conjunct now
    // refuses it. Constructed names: the pond holds no such product today, which is precisely why
    // the hole would have gone unmeasured. The sleeve is switched ON in each, or the pin proves
    // nothing about the rescue it is meant to close.
    assert_eq!(narrow_hit("xtrackers msci world technology 2x daily leveraged ucits etf"), Some("technolog"),
        "(#244) an earlier token still wins the first match — appending changed no incumbent verdict");
    assert_eq!(geo_tier_at("xtrackers msci world technology 2x daily leveraged ucits etf", 0.0, false, true, 0, 0, 0), None,
        "(#244) …and the SECTOR arm refuses it on the second token, so the rescue cannot launder gearing");
    assert_eq!(geo_tier_at("ishares msci world small cap 3x daily leveraged ucits etf", 99.0, false, false, 0, 0, 0), None,
        "(#244) …and the SIZE arm likewise, which is the arm with a live cap today");
    // (#244) THE TWO TOKENS MEASURED AND DELIBERATELY NOT SHIPPED, pinned so a later round cannot
    // add them without reading this. "bank" hits an ISSUER: DZ BANK's three funds are plain
    // trackers and must keep their sleeves. "dividend" would refuse a real yield tilt that already
    // loses the cheapest-TER sort on its own, so it buys a census entry and no row.
    for (n, tier) in [
        ("dz bank msci world ucits etf", 1u8),
        ("dz bank s&p 500 ucits etf", 3),
        ("dz bank euro stoxx 50 ucits etf", COUNTRY_TIER),
    ] {
        assert_eq!(geo_tier_at(n, 0.0, false, false, 7, 0, 0), Some(tier),
            "(#244) `bank` is NOT a NARROW token — the issuer is a bank, the fund is a broad tracker");
    }
    assert_eq!(geo_tier_at("vanguard ftse all-world high dividend yield ucits etf usd accumulation", 0.0, false, false, 7, 0, 0),
        Some(0), "(#244) `dividend` is NOT a NARROW token — VHYA.L keeps tier 0 and loses on TER instead");
    // (#233) the withholding escape, and the two sort terms that both have to agree about it.
    // TIER 3 AND `Some("Swap")` — the conjunction is the pin: each half alone is false, so a mutant
    // that drops either one is caught by the neighbours rather than by the positive case.
    assert!(us_withholding_free(Some("Swap"), 3), "(#233) a synthetic US fund pays no US withholding");
    assert!(!us_withholding_free(Some("Swap"), 2), "…the emerging sleeve above it holds no US dividends");
    assert!(!us_withholding_free(Some("Swap"), 4), "…nor the ex-US sleeve below it, which is the point of ex-US");
    assert!(!us_withholding_free(Some("Swap"), 0), "…and tier 0 is ~65% US but deliberately UNCREDITED this round");
    for repl in ["Full", "Opt", "Samp", "Hybr"] {
        assert!(!us_withholding_free(Some(repl), 3), "a PHYSICAL fund at tier 3 pays the treaty rate: {repl}");
    }
    assert!(!us_withholding_free(None, 3), "…and an unknown structure is never assumed synthetic");

    // (#233) `net_ter` is the identity at the shipped credit, which is non-negotiable #1 stated as a
    // test rather than as a claim. Only the swap-at-tier-3 case may move, and only by the credit.
    assert_eq!(net_ter(Some(0.15), 3, Some("Swap"), 0.0), 0.15, "(#233) credit 0.0 = the shipped lane, untouched");
    // a TOLERANCE, not `==`: 0.15 - 0.10 is 0.04999999999999999 in binary floating point, and the
    // sort this feeds uses `total_cmp`, which cares about the ORDER of two such values and never
    // about either one landing on a decimal a human would write.
    assert!((net_ter(Some(0.15), 3, Some("Swap"), 0.10) - 0.05).abs() < 1e-12,
        "…and the credit comes off the swap fund only");
    assert_eq!(net_ter(Some(0.03), 3, Some("Full"), 0.10), 0.03, "a physical fund is never credited, at any value");
    assert_eq!(net_ter(Some(0.15), 4, Some("Swap"), 0.10), 0.15, "…nor a swap fund outside the US tier");
    assert_eq!(net_ter(None, 3, Some("Full"), 0.0), 9.9, "no TER sorts LAST — the sentinel, not a real number");
    // the break that (#233) refused to fit to: SPYL.DE at 0.03 against AUM5.DE at 0.15 needs > 0.12.
    assert!(net_ter(Some(0.15), 3, Some("Swap"), 0.10) > net_ter(Some(0.03), 3, Some("Full"), 0.10),
        "(#233) at the SHIPPED 0.10 the physical S&P 500 tracker still wins its family slot");
    assert!(net_ter(Some(0.15), 3, Some("Swap"), 0.13) < net_ter(Some(0.03), 3, Some("Full"), 0.13),
        "…and 0.13 would flip it, which is why the value was NOT chosen from the outcome");

    // …and the country sleeve is hidden while the knob is off, on the same rule as the other three.
    assert!(!sleeve_visible(COUNTRY_TIER as usize, 0.35, true, true, 0, 0),
        "(#227) no OTHER sleeve's knob makes the country cell print");
    assert!(sleeve_visible(COUNTRY_TIER as usize, 0.0, false, false, 7, 0),
        "…and its own cap is what does");
    // …and the Nasdaq-100 sleeve, on that same rule, at the bottom of the ladder.
    assert!(!sleeve_visible(NASDAQ_TIER as usize, 0.35, true, true, 7, 0),
        "(#239) no OTHER sleeve's knob makes the Nasdaq-100 cell print — the country cap included");
    assert!(sleeve_visible(NASDAQ_TIER as usize, 0.0, false, false, 0, 1),
        "…and its own cap is what does");

    // (#207) "all country world": a SPACE where core::GEO spelled a hyphen, which is why two SPDR
    // ACWI funds (€14.8B and €6.6B) read as "not a broad-index name" until the (#203) census found
    // them. The ex-US pin is the ordering half — GEO is first-match-wins and the ex-US group is
    // listed FIRST precisely so a carve-out cannot be read as the whole planet.
    assert_eq!(hold_breadth_tier("State Street SPDR MSCI All Country World UCITS ETF"), 0);
    assert_eq!(hold_breadth_tier("SPDR MSCI All Country World Investable Market UCITS ETF"), 0);
    assert_eq!(hold_breadth_tier("SPDR MSCI All Country World ex USA UCITS ETF"), 4,
        "a carve-out is ex-US, not the planet — the ex-US tokens are listed first for this");
    // (#202) and an optional sleeve stays INVISIBLE while it is off, so the census line is
    // byte-identical. (#217) all FOUR combinations, because the two knobs are independent and the
    // `size off + factor on` cell is the one a `take`-based count got silently wrong: it would have
    // printed the factor sleeve's numbers under the `world small-cap` label.
    // (#218) …and the bound stops below the optional sleeves (three then, five since (#239)). Spelled off
    // `SIZE_TIER` rather than as more arithmetic on `HOLD_TIERS`: the geographic sleeves are exactly
    // the tiers BELOW the first optional one, which is what this loop means and what a literal 8
    // would stop meaning the next time the ladder grows.
    for tier in 0..SIZE_TIER as usize {
        assert!(sleeve_visible(tier, 0.0, false, false, 0, 0), "tier {tier}: a GEOGRAPHIC sleeve always prints");
        assert!(sleeve_visible(tier, 0.35, true, true, 0, 0), "tier {tier}: …whatever the optional knobs say");
    }
    // (#217) the two optional tiers sit at the END of the ladder, adjacent, in this order. Pinned as
    // LITERALS as well as relatively, because `SIZE_TIER = FACTOR_TIER - 1` is arithmetic and a
    // mutation gate can rewrite the operator: `+` puts a sleeve past the end of every `[_; HOLD_TIERS]`
    // array in `picks`, and `/` collapses the two onto one tier so the census prints one label twice.
    // If a further sleeve is ever added, THIS is the assertion that should fail first — and it did,
    // for (#227), which is the whole point of spelling it as a literal.
    assert_eq!(HOLD_TIERS, 13, "eight geographic sleeves plus the five optional ones");
    // (#239) the FIFTH optional sleeve, and it is the new bottom rung — so `COUNTRY_TIER` below is
    // now anchored to THIS constant rather than to `HOLD_TIERS`. Both are pinned as literals, which
    // is what proves the re-anchoring did not renumber a shipped sleeve: if `NASDAQ_TIER` had been
    // inserted anywhere but the end, `COUNTRY_TIER` would read 12 here and every tier pin in this
    // file would have moved under the golden fixtures.
    assert_eq!(NASDAQ_TIER, 12,
        "(#239) the Nasdaq-100 sleeve is LAST — the most concentrated row the lane admits, and the
        ladder is ordered broadest-first");
    assert_eq!(COUNTRY_TIER, 11,
        "(#227) the country sleeve is LAST — a single market is the least diversified row the lane
        admits, and the ladder is ordered broadest-first");
    assert_eq!(SECTOR_TIER, 10,
        "…the sector sleeve immediately before it. (#227) APPENDED at the bottom rather than
        inserted, which is why this literal and FACTOR_TIER's and SIZE_TIER's did NOT move");
    assert_eq!(FACTOR_TIER, 9, "…the factor sleeve immediately before it — and `hold_breadth_tier`'s
        fallback is PINNED here, so it no longer follows whichever sleeve happens to be last");
    assert_eq!(SIZE_TIER, 8, "…and the size sleeve before that, never level with either");
    assert_eq!(hold_breadth_tier("Berkshire Hathaway Inc."), FACTOR_TIER,
        "a name with no geography lands in the PINNED fallback, not in the last sleeve");
    // (#227) …and that fallback MUST NOT follow the ladder to the country sleeve. If it ever did,
    // every geography-less STOCK in the pond would land in a sleeve that PRINTS, which is the one
    // way this round could put Berkshire Hathaway in the CORE table.
    assert_ne!(hold_breadth_tier("Berkshire Hathaway Inc."), COUNTRY_TIER,
        "(#227) the geography-less fallback is FACTOR_TIER and must never be the country sleeve");

    // (#287) `HOLD_TIER_LABELS` is indexed by exactly what `hold_breadth_tier` returns, so a label
    // that drifts off the chain would have `size` name the WRONG market for a vetted hold — the one
    // way this round's disclosure line could mislead. Each optional sleeve is asserted against its
    // OWN constant, never a literal: the five are a descending chain and `SIZE_TIER = FACTOR_TIER - 1`
    // is arithmetic a mutation can rewrite, which is the same trap the literal pins above exist for.
    // The geographic half is pinned through `hold_breadth_tier` itself rather than by index, so the
    // label is tied to the function's own answer and not to a second spelling of the ladder.
    assert_eq!(HOLD_TIER_LABELS.len(), HOLD_TIERS, "one label per tier, or an index can panic");
    assert_eq!(HOLD_TIER_LABELS[SIZE_TIER as usize], "size");
    assert_eq!(HOLD_TIER_LABELS[FACTOR_TIER as usize], "factor");
    assert_eq!(HOLD_TIER_LABELS[SECTOR_TIER as usize], "sector");
    assert_eq!(HOLD_TIER_LABELS[COUNTRY_TIER as usize], "country");
    assert_eq!(HOLD_TIER_LABELS[NASDAQ_TIER as usize], "NASDAQ");
    for (fund, label) in [
        ("Vanguard FTSE All-World UCITS ETF", "all-world"),
        ("iShares Core MSCI World UCITS ETF", "developed"),
        ("iShares Core MSCI EM IMI UCITS ETF", "emerging"),
        ("Vanguard S&P 500 UCITS ETF", "US"),
        ("SPDR MSCI All Country World ex USA UCITS ETF", "ex-US"),
    ] {
        assert_eq!(HOLD_TIER_LABELS[hold_breadth_tier(fund) as usize], label,
            "{fund} must print as {label}");
    }
    // …and no two tiers share a label: `size` groups the unfunded remainder BY this string, so a
    // duplicate would silently merge two different markets into one printed group.
    let mut seen = HOLD_TIER_LABELS.to_vec();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), HOLD_TIERS, "labels are distinct — grouping by them must not merge tiers");

    // (#227) the country sleeve, off and on. OFF is the shipped lane and what non-negotiable #1
    // rests on: every one of these names is refused at leg 0 exactly as it was before this round.
    for (fund, why) in [
        ("xtrackers dax ucits etf 1c", "DAX"),
        ("amundi core euro stoxx 50 ucits etf eur acc", "Euro Stoxx 50"),
        ("ubs core msci emu ucits etf eur acc", "MSCI EMU"),
        ("vanguard ftse 100 ucits etf gbp accumulation", "FTSE 100"),
        ("franklin ftse korea ucits etf", "Korea"),
        ("franklin ftse india ucits etf", "India"),
        ("franklin ftse china ucits etf", "China"),
    ] {
        assert_eq!(geo_tier_at(fund, 0.0, false, false, 7, 0, 0), Some(COUNTRY_TIER),
            "{why}: the country sleeve claims it");
        assert_eq!(geo_tier_at(fund, 0.0, false, false, 0, 0, 0), None,
            "{why}: …and refuses it with the knob off, which is the shipped lane");
        assert_eq!(geo_tier_at(fund, 0.35, true, true, 0, 0, 0), None,
            "{why}: no OTHER sleeve's knob opens this one");
    }
    // (#234) the two spellings (#233) made reachable. Both were in (#227)'s twenty-refused list —
    // measured against a pond that refused every synthetic fund — and both now reach exactly one
    // clearing fund. They are pinned at COUNTRY_TIER and, like their seven elders, must vanish with
    // the sleeve knob off.
    for (fund, why) in [
        ("amundi cac 40 ucits etf acc", "CACC.PA, the fund cac 40 reaches"),
        ("ubs core spi etf chf acc", "SPIA.SW, the fund the delimited spi spelling reaches"),
    ] {
        assert_eq!(geo_tier_at(fund, 0.0, false, false, 9, 0, 0), Some(COUNTRY_TIER),
            "{why}: the country sleeve claims it");
        assert_eq!(geo_tier_at(fund, 0.0, false, false, 0, 0, 0), None,
            "{why}: …and refuses it with the knob off");
    }
    // (#234) THE `spi` HAZARD, which is why the token carries a space on BOTH sides. `hold_name_tokens`
    // ships OFF, so `hit` is a bare `contains` and a naked "spi" is three letters that occur inside
    // ordinary words. These names must never reach the country sleeve.
    for (no, why) in [
        ("invesco spin-off opportunities ucits etf", "'spin' is not the Swiss Performance Index"),
        ("ishares inspired growth ucits etf", "'inspi' is not 'spi' at a boundary either"),
    ] {
        assert_ne!(geo_tier_at(no, 0.0, false, false, 9, 0, 0), Some(COUNTRY_TIER), "{no}: {why}");
    }
    // (#234) THE `growth` GAP. NARROW spelled value, quality, momentum and equal weight but never
    // growth, so a Russell 1000 GROWTH fund read as a US GEOGRAPHIC core — the one fund in the live
    // pond that did. `geo_tier` says the rule is geography, never industry or style; this is the
    // style half finally enforced.
    assert_eq!(narrow_hit("ishares russell 1000 growth ucits etf usd acc"), Some("growth"),
        "a growth tilt is a STYLE and must be refused before any sleeve sees it");
    assert_eq!(geo_tier_at("ishares russell 1000 growth ucits etf usd acc", 0.0, false, false, 0, 0, 0), None,
        "…so tier 3 must no longer claim it, which is what takes the US sleeve back to four families");
    // …while the PLAIN index keeps its tier, so the token refuses the tilt and not the family.
    assert_eq!(geo_tier_at("ishares russell 1000 ucits etf usd acc", 0.0, false, false, 0, 0, 0), Some(3),
        "russell 1000 without the tilt is still a US geographic index");
    // APPENDED, NOT INSERTED: `narrow_hit` returns the FIRST token in NARROW order, so a "Quality
    // Dividend Growth" fund must still report "quality" and keep reaching the FACTOR sleeve. Placing
    // "growth" any earlier in the array silently re-files every one of them.
    assert_eq!(narrow_hit("wisdomtree us quality dividend growth ucits etf - usd acc"), Some("quality"),
        "first-match order is load-bearing: growth is appended so it cannot preempt quality");
    // (#234) ONE TOKEN FOR BOTH SPELLINGS OF GLOBAL ALL-CAP. `("global all cap", 0)` could not reach
    // VALL.L (EUR 0.07% FTSE Global All-Cap) because `hit` is a bare `contains` and the fund carries
    // a HYPHEN — (#231)'s LEFT OPEN, and exactly the failure `geo_miss_census`'s doc names for
    // "all-country". `("global all", 0)` reaches both spellings at the SAME tier, so no fund can be
    // misfiled by the extra reach.
    for (fund, why) in [
        ("vanguard funds plc - vanguard ftse global all-cap ucits etf usd acc", "the hyphen VALL.L carries"),
        ("vanguard ftse global all cap ucits etf usd acc", "…and the spelling the old token assumed"),
    ] {
        assert_eq!(geo_tier_at(fund, 0.0, false, false, 0, 0, 0), Some(0), "{why}: all-cap is an ALL-WORLD sleeve");
    }
    // …and the reach is still bounded by NARROW, which runs first: the ESG share class stays refused.
    assert_eq!(geo_tier_at("vanguard esg global all cap ucits etf (usd) accumulating", 0.0, false, false, 0, 0, 0), None,
        "a tilt word still refuses the fund before any GEO token is consulted");

    // What it must still REFUSE. The first is the reason `core::COUNTRY` may never hold a bare
    // `uk` token: 11 funds in the live pond carry an ex-UK spelling, and the token would drag every
    // one of them out of the Europe sleeve. The rest are the populations the sleeve must not reach.
    for (no, why) in [
        ("kotak indo-pacific ucits etf", "'indo' is not 'india' — and a region is not a country"),
        ("xtrackers ii china government bond ucits etf", "a bond fund never reaches a sleeve"),
        ("ubs msci china esg universal ucits etf", "an ESG overlay is refused before this sleeve"),
        ("ishares msci em ex china ucits etf usd acc", "a carve-out is EMERGING, not a China bet"),
    ] {
        assert_ne!(geo_tier_at(no, 0.0, false, false, 7, 0, 0), Some(COUNTRY_TIER), "{no}: {why}");
    }
    // …and the ex-UK case, which is why `core::COUNTRY` may never hold a bare `uk` token: 11 funds
    // in the live pond carry an `ex uk`/`ex-uk` spelling, and such a token would drag every one of
    // them out of the Europe sleeve into this one. `ftse 100` is the safe spelling.
    assert_eq!(geo_tier_at("vanguard ftse developed europe ex uk ucits etf", 0.0, false, false, 7, 0, 0),
        Some(5), "(#227) an ex-UK fund stays EUROPE, sleeve open or not");
    // (#244) GEARED FUNDS ARE REFUSED HERE NOW, and the direction of this pin is the whole receipt.
    // (#227) asserted the OPPOSITE — "a 2x DAX fund DOES reach this sleeve at leg 0", dying one leg
    // later on TER — and (#239) deferred the fix to a round of its own. This is that round: `NARROW`
    // spells gearing, so the fund never reaches a sleeve and TER never has to carry it. The pin is
    // UPDATED rather than dropped, because it is what makes the change impossible to ship silently.
    assert_eq!(geo_tier_at("l&g dax daily 2x long ucits etf", 0.0, false, false, 7, 0, 0), None,
        "(#244) a geared fund is refused at leg 0 — NARROW now spells leverage");
    // (#228) …and the momentum row's own reachability, both ways round. The token is a NARROW one,
    // so with the factor sleeve OFF the fund is refused at leg 0 exactly as it is today — that is
    // non-negotiable #1 spelled as a test, not an assertion in prose.
    assert_eq!(geo_tier_at("xtrackers msci world momentum ucits etf 1c", 0.0, true, false, 0, 0, 0),
        Some(FACTOR_TIER), "(#228) a WORLD momentum fund reaches the factor sleeve");
    assert_eq!(geo_tier_at("xtrackers msci world momentum ucits etf 1c", 0.0, false, false, 0, 0, 0), None,
        "(#228) …and with the sleeve off it is refused, byte-identical to before the token landed");
    // FACTOR_GEO [0, 1] is UNTOUCHED and still binds: a EUROPE momentum fund is two bets under one
    // name and reaches NO sleeve, with the factor sleeve on or off.
    assert_eq!(geo_tier_at("ishares msci europe momentum factor ucits etf", 0.0, true, false, 0, 0, 0), None,
        "(#228) FACTOR_GEO still refuses a regional factor fund");
    assert_eq!(ter_cap_for(COUNTRY_TIER, 0.35, 0.25), 0.25,
        "(#227) …and the sleeve is judged against the BASE cap, which is what refuses it");
    // (#227) THE REGRESSION PIN FOR THIS ROUND. `sleeve_family_of` falls through to
    // `geo_family_of`, which answers None for every single-market fund — so without the COUNTRY arm
    // all four DAX wrappers and the India fund key alike ("?" via picks' `unwrap_or`) and (#214)'s
    // family-first fill sees ONE family across the whole sleeve. It would then spend every row on
    // DAX and never reach India, China or Korea, silently, with the table still printing.
    assert_eq!(sleeve_family_of("Xtrackers DAX UCITS ETF 1C"), Some("dax"));
    assert_eq!(sleeve_family_of("Deka DAX UCITS ETF"), Some("dax"));
    assert_eq!(sleeve_family_of("Franklin FTSE India UCITS ETF"), Some("india"));
    let fams: std::collections::HashSet<_> = [
        "Xtrackers DAX UCITS ETF 1C",
        "Amundi ETF DAX UCITS ETF DR",
        "Deka DAX UCITS ETF",
        "Franklin FTSE India UCITS ETF",
    ]
    .iter()
    .map(|n| sleeve_family_of(n))
    .collect();
    assert_eq!(fams.len(), 2, "(#227) three DAX wrappers and one India fund are TWO families, not one");
    // …and a fund WITH a geography keeps its geographic family, so no existing key can move.
    assert_eq!(sleeve_family_of("iShares Core MSCI World UCITS ETF USD (Acc)"), Some("msci world"),
        "(#227) the COUNTRY arm is an `or_else` BELOW geo_family_of and must not shadow it");
    // (#239) THE FIFTH SLEEVE, and the census that earned it. Live 2026-09-05 over 4568 EU-buyable
    // ETFs: 66 carry `nasdaq` as their FIRST narrow token, and exactly FIVE clear every hold leg at
    // the UNMOVED 0.25% cap — NASD.L 0.22%, EQQS.L 0.20%, XNAS.L 0.20%, ANX.PA 0.23%, ANXU.L 0.23%.
    // All five track the SAME index, so the cap is 1 by (#220): the measured family count, never a
    // number that yields a nicer table. The knob-off half is what non-negotiable #1 rests on.
    let nasdaq_fund = "amundi core nasdaq-100 swap ucits etf acc";
    assert_eq!(geo_tier_at(nasdaq_fund, 0.35, true, true, 9, 0, 0), None,
        "(#239) sleeve off -> refused at leg 0, with ALL FOUR older sleeves wide open");
    assert_eq!(geo_tier_at(nasdaq_fund, 0.0, false, false, 0, 1, 0), Some(NASDAQ_TIER),
        "…and its own cap is the only thing that admits it");
    // the sleeve's own admission rule, exercised directly with the cap PASSED — (#204): a knob is a
    // process-wide OnceLock no test can flip, so a branch reachable only with the sleeve open is one
    // the mutation gate cannot reach unless the number is an argument.
    assert_eq!(nasdaq_sleeve_tier(nasdaq_fund, "nasdaq", 0), None, "0 = sleeve off");
    assert_eq!(nasdaq_sleeve_tier(nasdaq_fund, "nasdaq", 1), Some(NASDAQ_TIER), "cap on -> the thirteenth sleeve");
    assert_eq!(nasdaq_sleeve_tier("ishares msci world small cap ucits etf", "small", 1), None,
        "a fund whose FIRST narrow token is not `nasdaq` never reaches this sleeve, whatever else its name holds");
    // BOTH spellings, because the live pond writes the index two ways and the precision filter is a
    // literal list. XNAS.L is the unhyphenated one and it is EUR 1.98B, so the omission would cost a
    // family member silently.
    for (fund, why) in [
        ("invesco nasdaq-100 swap ucits etf acc", "EQQS.L, 0.20%, EUR 2.02B"),
        ("xtrackers nasdaq 100 ucits etf 1c", "XNAS.L, 0.20%, EUR 1.98B — the UNHYPHENATED spelling"),
        ("amundi nasdaq-100 swap etf eur acc", "ANX.PA, 0.23%, EUR 1.52B"),
    ] {
        assert_eq!(geo_tier_at(fund, 0.0, false, false, 0, 1, 0), Some(NASDAQ_TIER), "{why}");
    }
    // THE PRECISION FILTER. The bare `nasdaq` token STAYS in [`NARROW`] and is what still refuses
    // everything the sleeve must not claim: an exchange is not an index, and a different index of
    // the same exchange is not the Nasdaq-100 however the name opens.
    for (no, why) in [
        ("invesco nasdaq next generation 100 ucits etf acc", "the 101st-200th names — a DIFFERENT index"),
        ("ishares nasdaq us biotechnology ucits etf", "a sector fund wearing the exchange's name"),
        ("first trust nasdaq clean edge green energy ucits etf", "a theme, not the exchange's top 100"),
    ] {
        assert_eq!(geo_tier_at(no, 0.0, false, false, 0, 1, 0), None, "{no}: {why}");
    }
    // …and the WRAPPER CLASSES. THIS LIST WAS NOT PLANNED: the covered-call line below was written
    // as a precision-filter pin and went RED at Some(12), which is the sleeve claiming an options
    // overlay as a Nasdaq-100 tracker. `QQQ5.L` is the same hole with live money behind it — 0.15%
    // TER, refused only by the share-class leg. (#239) scoped these four to this sleeve because a
    // global append would have moved (#227)'s geared-DAX placement; (#244) IS the round that moved
    // it, so they now live in `NARROW` and `NASDAQ_NOT` is gone. All four still return None — what
    // changed is WHICH clause refuses them, from the deleted list to the third conjunct below.
    for (no, why) in [
        ("ishares nasdaq-100 covered call ucits etf", "an options overlay is not the index it writes on"),
        ("global x nasdaq 100 buffer ucits etf", "a defined-outcome wrapper caps the upside this lane buys"),
        ("leverage shares 5x long nasdaq 100 etp", "QQQ5.L — the live one, and daily reset is not a hold"),
        ("granitshares 3x long nasdaq 100 daily etp", "…and the other house's spelling of the same instrument"),
    ] {
        assert_eq!(geo_tier_at(no, 0.0, false, false, 0, 1, 0), None, "{no}: {why}");
    }
    // …and the THIRD CONJUNCT, which refuses a Nasdaq-100 wrapper carrying any OTHER narrow token.
    // Not decoration: it is the whole reason the single row stays a plain index tracker. Every name
    // below is live and was refused by exactly this clause in the (#239) census.
    for (no, why) in [
        ("invesco nasdaq-100 esg ucits etf acc", "NESG.L — a screen on the index is not the index"),
        ("ishares nasdaq 100 equal weight ucits etf usd acc", "IEWQ.SW — a reweighting is a second bet"),
        ("amundi nasdaq-100 daily hedged eur ucits etf", "NDXH.PA — a currency wrapper, (#222)'s rule"),
        ("amundi nasdaq-100 ucits etf eur h acc", "ANAE.MI — the mid-word hedge class (#215) spells"),
    ] {
        assert_eq!(geo_tier_at(no, 0.0, false, false, 0, 1, 0), None, "{no}: {why}");
    }
    // (#239) THE FAMILY KEY, the same regression (#217), (#218) and (#227) each record in turn: a
    // Nasdaq name carries no GEO token, so without the NASDAQ arm on `sleeve_family_of` every fund
    // in the sleeve keys "?" alike and (#214)'s family-first fill sees one nameless family.
    assert_eq!(sleeve_family_of("Amundi Core Nasdaq-100 Swap UCITS ETF Acc"), Some("nasdaq"));
    assert_eq!(sleeve_family_of("Xtrackers NASDAQ 100 UCITS ETF 1C"), Some("nasdaq"),
        "(#239) …at BOTH spellings, so the five wrappers are ONE family and take ONE row");
    // ZERO REMOVALS, this round's pre-registered stop rule: a new BOTTOM rung is pure addition. No
    // fund an older sleeve claims can move, because `nasdaq` appears in none of SIZE/FACTOR/SECTOR
    // and the arm is the LAST `or_else` in `geo_tier_at`'s chain. Asserted with the new cap OPEN,
    // which is the only setting under which the claim could fail.
    for (fund, tier, why) in [
        ("ishares msci world small cap ucits etf", SIZE_TIER, "(#202) size"),
        ("xtrackers msci world momentum ucits etf 1c", FACTOR_TIER, "(#228) factor"),
        ("xtrackers msci world information technology ucits etf 1c", SECTOR_TIER, "(#218) sector"),
        ("xtrackers dax ucits etf 1c", COUNTRY_TIER, "(#227) country"),
    ] {
        assert_eq!(geo_tier_at(fund, 0.35, true, true, 9, 1, 0), Some(tier),
            "{why}: keeps its fund with the Nasdaq sleeve OPEN — ZERO REMOVALS");
    }
    // …and the GEOGRAPHIC rungs are untouched too, which is the half a sleeve-only sweep misses.
    // (#234) refused a US cap raise 4->5 because the fifth family was a STYLE, and this round does
    // not reopen that: `hold_per_tier_us` is not read here and does not move.
    assert_eq!(geo_tier_at("xtrackers msci usa equity ucits etf", 0.0, false, false, 0, 1, 0), Some(3),
        "(#239) the US sleeve keeps its funds — a separate tier is not the cap raise (#234) refused");
    assert_eq!(geo_tier_at("ishares core msci world ucits etf usd acc", 0.0, false, false, 0, 1, 0), Some(1),
        "…and so does developed, the rung a Nasdaq tracker would be mistaken for");

    // (#251) THE SIXTH FALL-THROUGH ARM. `L&G Global Equity UCITS ETF` (LGGL.L, EUR 1.5B, 0.10%, IE,
    // Acc, full replication) names no index at all — it tracks Solactive Core Developed Markets Large
    // & Mid Cap — so `GEO`, which keys on INDEX names, cannot see it, and `GEO`'s own doc parked it in
    // the `GEO blind spot` as "tier 0 or 1 unresolved". The index resolves it: DEVELOPED, tier 1.
    let lggl = "l&g global equity ucits etf";
    assert_eq!(geo_tier_at(lggl, 0.35, true, true, 9, 1, 0), None,
        "(#251) cap 0 -> the arm is INERT with every OLDER sleeve wide open. Non-negotiable #1 rests \
         on this half, and this is the only setting under which the claim could fail");
    assert_eq!(geo_tier_at(lggl, 0.0, false, false, 0, 0, 4), Some(1),
        "…and its own cap is the only thing that admits it, at the developed rung");
    // the arm's admission rule exercised DIRECTLY with the cap PASSED — (#204)'s rule: the knob is a
    // process-wide `OnceLock` no test can flip, so a branch that fires only with the sleeve open is
    // one the mutation gate cannot reach unless the number is an argument.
    assert_eq!(developed_equity_tier(lggl, 0), None, "0 = the arm is off");
    assert_eq!(developed_equity_tier(lggl, 4), Some(1), "cap on -> the developed sleeve");
    assert_eq!(developed_equity_tier("ishares core msci world ucits etf usd acc", 4), None,
        "…and a fund NAMING its index never reaches this arm — `geo_hit` answered first");
    // THE TWO GUARDS, both live names off the same census. `3DGH.L` is the one that matters: TER and
    // AUM are BOTH n/a, so (#240)'s `hold_allow_unknown_ter` and the AUM leg's missing-data pass mean
    // nothing downstream would refuse it — this list is the only thing between a GBP-hedged share
    // class and the CORE table.
    for (no, why) in [
        ("schroder global equity active ucits etf", "SAHE.DE, EUR 1.1B — an active fund is not an index"),
        ("robeco 3d global equity ucits etf gbp (h)", "3DGH.L — the hedged class, refused by NAME alone"),
    ] {
        assert_eq!(developed_equity_tier(no, 4), None, "{no}: {why}");
        assert_eq!(geo_tier_at(no, 0.35, true, true, 9, 1, 4), None,
            "…and the whole ladder agrees with its own arm: {no}");
    }
    // THE BOND HAZARD, which `GEO`'s doc calls the whole risk of a generic `global` token. Every name
    // below is live in the same blind-spot census, and the token carries `equity`, which none of them
    // does — that word is what makes a marketing phrase safe here.
    for (no, why) in [
        ("ishares global aggregate bond ucits etf", "a bond fund — the exact hazard `GEO`'s doc names"),
        ("invesco physical gold etc", "…a metal"),
        ("lyxor smart overnight return ucits etf", "…and cash"),
    ] {
        assert_eq!(developed_equity_tier(no, 4), None, "{no}: {why}");
    }
    // ZERO REMOVALS, this round's pre-registered stop rule, and here it is an ORDERING argument, not
    // a vocabulary one: the arm is the LAST `or_else` in the chain, so `geo_hit` and the country
    // sleeve have both already answered and no fund either of them claims can move. Asserted with the
    // new cap OPEN alongside every sibling, the only setting under which the claim could fail.
    for (fund, tier, why) in [
        ("vanguard ftse all-world ucits etf usd acc", 0, "all-world, the rung a `global` token would steal"),
        ("ishares core msci world ucits etf usd acc", 1, "developed itself — by INDEX, not by the arm"),
        ("ishares core msci em imi ucits etf", 2, "emerging"),
        ("xtrackers msci usa equity ucits etf", 3, "US — and (#234)'s refused cap raise is not reopened"),
        ("ubs msci world ex usa ucits etf usd acc", 4, "ex-US"),
        ("ishares msci world small cap ucits etf", SIZE_TIER, "(#202) size"),
        ("xtrackers msci world momentum ucits etf 1c", FACTOR_TIER, "(#228) factor"),
        ("xtrackers msci world information technology ucits etf 1c", SECTOR_TIER, "(#218) sector"),
        ("xtrackers dax ucits etf 1c", COUNTRY_TIER, "(#227) country"),
        ("amundi core nasdaq-100 swap ucits etf acc", NASDAQ_TIER, "(#239) Nasdaq-100"),
    ] {
        assert_eq!(geo_tier_at(fund, 0.35, true, true, 9, 1, 4), Some(tier),
            "{why}: keeps its fund with the developed arm OPEN — ZERO REMOVALS");
    }
    // …and the CAP half of the same knob, which is why the token cannot ship alone: at the shared 3 a
    // fourth family would EVICT VHVE.L (the only `ftse developed` fund) under `hold_family_first`,
    // and a lost exposure is what (#213)'s family-for-family standard forbids.
    assert_eq!(tier_cap(1, 3, 0, 4, 0, 0, 0, 0, 0, 0, 0), 4, "(#251) the developed sleeve takes its own cap");
    assert_eq!(tier_cap(1, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0), 3, "0 = no override, inherit the shared cap");
    assert_eq!(tier_cap(0, 3, 7, 4, 0, 0, 0, 0, 0, 0, 0), 7, "all-world keeps its precedence over it");
    assert_eq!(tier_cap(2, 3, 0, 4, 0, 0, 0, 0, 0, 0, 0), 3, "…and the sleeve BELOW it is untouched");

    // (#240) THE MISFILES THE TER LEG WAS HIDING. Each name below cleared every hold leg BUT TER on
    // the live 2026-09-05 census, so each was a row waiting for the pond to serve one number — and
    // `NARROW`'s own (#216) block had already warned about exactly this shape with WXMEG.SW, "the
    // live hazard … it dies only on TER unknown". Asserted with EVERY sleeve wide open, which is the
    // only setting under which a rescue arm could quietly claim one of them back.
    for (fund, why) in [
        ("ishares msci em latin america ucits etf usd (acc)",
            "LAMT.AS — ONE EM REGION filing in the EMERGING sleeve on the `msci em ` key"),
        ("kraneshares csi china internet ucits etf eur acc",
            "KWEH.L — ONE THEME filing in the SINGLE-COUNTRY sleeve on its China token"),
        ("ubs msci world ex usa ucits etf hchf acc",
            "WXUSCH.SW — this one PRINTED: the first hedged share class the table would ever show"),
        ("ubs nasdaq-100 ucits etf hchf acc",
            "QQQC.SW — the same currency wrapper, one sleeve over"),
        ("ubs msci acwi ucits etf husd acc", "the hUSD spelling of the same UBS class"),
        ("ubs msci united kingdom ucits etf hgbp acc", "…and hGBP, so the vocabulary is closed"),
    ] {
        assert_eq!(geo_tier_at(fund, 0.35, true, true, 9, 1, 0), None, "{fund}: {why}");
    }
    // …and the ONE misfile fixed by RE-FILING rather than by refusal. A Russell 2000 fund IS a US
    // small-cap fund, which is what the (#202) sleeve exists for, so deleting it would trade one
    // wrong answer for another. This needs BOTH the `NARROW` entry and the `SIZE` one.
    let ru2k = "ishares russell 2000 swap ucits etf usd (acc)";
    assert_eq!(narrow_hit(ru2k), Some("russell 2000"), "(#240) the name never says `small` — that is the defect");
    assert_eq!(geo_tier_at(ru2k, 0.0, false, false, 0, 0, 0), None,
        "(#240) with the size sleeve SHUT the token simply refuses, as every NARROW token does");
    assert_eq!(geo_tier_at(ru2k, 0.35, true, true, 9, 1, 0), Some(SIZE_TIER),
        "(#240) RU2K.L — a US SMALL-CAP index was filing in the US BROAD sleeve; the SIZE entry re-files it");
    // THE ORDERING IS LOAD-BEARING, and this pin is what says so out loud. R2US.L is a PRINTED CORE
    // row whose name carries BOTH "small" (index 19) and "russell 2000" (index 51). `narrow_hit`
    // returns the FIRST, so the fund keeps the rescue it already had — that is the entire ZERO
    // REMOVALS argument for this token, and a later reorder of NARROW would break it in silence.
    let r2us = "state street spdr russell 2000 us small cap ucits etf";
    assert_eq!(narrow_hit(r2us), Some("small"), "(#240) APPENDED, never inserted — (#234)'s rule, load-bearing here");
    assert_eq!(geo_tier_at(r2us, 0.35, true, true, 9, 1, 0), Some(SIZE_TIER),
        "(#240) R2US.L keeps its sleeve, and its row, with the new token live — ZERO REMOVALS");
    // ZERO REMOVALS for the other three tokens the same way: the UNHEDGED sibling of the class that
    // motivated them is untouched, so the tokens refuse a wrapper and never an index.
    assert_eq!(geo_tier_at("ubs msci world ex usa ucits etf usd acc", 0.35, true, true, 9, 1, 0), Some(4),
        "(#240) the hedge tokens refuse a SHARE CLASS, not the fund — the plain class keeps ex-US");
    assert_eq!(geo_tier_at("ishares nasdaq 100 swap ucits etf usd (acc)", 0.0, false, false, 0, 1, 0), Some(NASDAQ_TIER),
        "(#240) N100.L — admitted by the knob, and correctly filed, which is what the round is for");

    let size = SIZE_TIER as usize;
    let factor = FACTOR_TIER as usize;
    assert!(!sleeve_visible(size, 0.0, false, false, 0, 0) && !sleeve_visible(factor, 0.0, false, false, 0, 0),
        "both off -> the eight geographic sleeves only, byte-identical to the shipped line");
    assert!(sleeve_visible(size, 0.35, false, false, 0, 0) && !sleeve_visible(factor, 0.35, false, false, 0, 0),
        "size on, factor off -> the ninth sleeve joins and the tenth does not");
    assert!(!sleeve_visible(size, 0.0, true, false, 0, 0) && sleeve_visible(factor, 0.0, true, false, 0, 0),
        "size OFF, factor ON -> the combination a count could not express");
    assert!(sleeve_visible(size, 0.35, true, false, 0, 0) && sleeve_visible(factor, 0.35, true, false, 0, 0),
        "both on -> the full ten-cell ladder");
    // (#218) the THIRD knob is independent of the other two in both directions — the pair of cases a
    // count could never have expressed, now that there are three sleeves to order wrongly.
    let sector = SECTOR_TIER as usize;
    assert!(!sleeve_visible(sector, 0.35, true, false, 0, 0),
        "sector OFF while BOTH others are on -> the eleventh cell stays hidden");
    assert!(sleeve_visible(sector, 0.0, false, true, 0, 0)
        && !sleeve_visible(size, 0.0, false, true, 0, 0)
        && !sleeve_visible(factor, 0.0, false, true, 0, 0),
        "sector ON alone -> only the eleventh cell joins, and it is not printed under another label");

    // (round 47) Yahoo fallback facts count for the H flag via ter_shown/aum_shown — a venue fund with
    // no BF TER/AUM but Yahoo facts qualifies; BF stays authoritative when both are present.
    let mut q = Quote::stub("X", "", "", "Vanguard S&P 500 UCITS ETF USD Acc");
    q.replication = Some("Full");
    q.use_of_profits = Some("Acc");
    q.ter_fallback = Some(0.07);
    q.aum_fallback = Some(5e9);
    assert!(hold_suitable(&q));
    q.expense_ratio = Some(0.30); // BF answers dear -> fallback must NOT mask it
    assert_eq!(q.ter_shown(), Some(0.30));
    assert!(!hold_suitable(&q));

    // (round 49) hold_miss_reason: first failing leg, printable; None == hold_suitable by construction
    let miss = |name: &str, ter: Option<f64>, repl: Option<&'static str>, use_: Option<&'static str>, aum: Option<f64>| {
        let mut q = Quote::stub("X", "", "", name);
        q.expense_ratio = ter;
        q.replication = repl;
        q.use_of_profits = use_;
        q.aum_eur = aum;
        hold_miss_reason(&q)
    };
    // (#233) the same fixture with `allow_swap` PASSED instead of read. The two replication pins
    // below became config-dependent the moment tests/ci-settings.yaml armed the knob — the same
    // shape (#210)/(#218) hit when their sleeves shipped on — so they are asked here at BOTH
    // settings and never through the reader. (#204)'s rule: a branch that only fires when a knob is
    // on is one the mutation gate cannot reach unless the flag is an argument.
    let miss_swap = |name: &str, repl: Option<&'static str>, allow_swap: bool| {
        let mut q = Quote::stub("X", "", "", name);
        q.expense_ratio = Some(0.15);
        q.replication = repl;
        q.use_of_profits = Some("Acc");
        q.aum_eur = Some(2.6e9);
        hold_miss_leg_with(&q, allow_swap, false, 0.0, false, false, 0, 0, 0)
    };
    // (#240) the TER leg's own PASSED-flag fixture, `miss_swap`'s sibling and for the same reason:
    // tests/ci-settings.yaml arms `hold_allow_unknown_ter`, so a literal "TER unknown" pin asserts
    // the opposite there. `ter` is the BF field and `ter_fallback` is left None, so `ter_shown()`
    // answers None exactly when the caller says so — the datum neither feed carried.
    let miss_ter = |ter: Option<f64>, allow_unknown_ter: bool| {
        let mut q = Quote::stub("X", "", "", "Vanguard S&P 500 UCITS ETF");
        q.expense_ratio = ter;
        q.replication = Some("Full");
        q.use_of_profits = Some("Acc");
        q.aum_eur = Some(2e9);
        hold_miss_leg_with(&q, false, allow_unknown_ter, 0.0, false, false, 0, 0, 0)
    };
    assert_eq!(miss("Vanguard S&P 500 UCITS ETF USD Acc", Some(0.07), Some("Full"), Some("Acc"), Some(28.8e9)), None); // VUAA passes all
    // (#239) config-dependent, for the reason the `hold` line above is. The MESSAGE keeps an
    // unconditional pin on the line below — VanEck Semiconductor names no index at all, so it is
    // refused at leg 0 by every knob setting and a mutant rewriting the string is caught in both
    // regimes. Losing that would have been the real cost of making this line conditional.
    assert_eq!(miss("Amundi Nasdaq-100 UCITS ETF", Some(0.22), Some("Full"), Some("Acc"), Some(5.8e9)).as_deref(),
        (crate::config::hold_per_tier_nasdaq() == 0).then_some("not a broad-index name (sector/thematic/factor tilt)"));
    assert_eq!(miss("VanEck Semiconductor UCITS ETF", Some(0.15), Some("Full"), Some("Acc"), Some(2.5e9)).as_deref(),
        Some("not a broad-index name (sector/thematic/factor tilt)"));
    assert_eq!(miss("Vanguard S&P 500 ETF", Some(0.03), Some("Full"), Some("Acc"), Some(2e9)).as_deref(), Some("no UCITS token in the name"));
    // (#240) the TER leg at BOTH settings of its knob. Leg 2 is the index the funnel buckets on,
    // so it is pinned alongside the message. The OVER-CAP arm is asked at both settings too: it sits
    // OUTSIDE the knob on purpose, so a mutant that made the whole leg inert is caught even with the
    // knob on, and no setting can buy a fund whose cost we know and dislike.
    assert_eq!(miss_ter(None, false), Some((2, "TER unknown".to_string())),
        "unknown TER OFF = a datum neither feed carried still refuses, which is the breach itself");
    assert_eq!(miss_ter(None, true), None, "(#240) unknown TER ON = missing data PASSES, non-negotiable #5");
    assert_eq!(miss_ter(Some(0.30), false), Some((2, "TER 0.30% > 0.25% cap".to_string())));
    assert_eq!(miss_ter(Some(0.30), true), Some((2, "TER 0.30% > 0.25% cap".to_string())),
        "(#240) a KNOWN dear TER refuses at BOTH settings — the knob is about absent data, not price");
    assert_eq!(miss_ter(Some(0.07), true), None, "a cheap known TER is unaffected by the knob");
    assert_eq!(miss("Vanguard FTSE All-World UCITS ETF", Some(0.30), Some("Full"), Some("Acc"), Some(15e9)).as_deref(), Some("TER 0.30% > 0.25% cap"));
    // (#233) AUM5.DE, the fund this round is about, at both settings of the knob. Leg 3 is the
    // index the funnel buckets on, so it is pinned alongside the message rather than instead of it.
    assert_eq!(miss_swap("Amundi S&P 500 Swap UCITS ETF", Some("Swap"), false),
        Some((3, "replication Swap (needs physical)".to_string())),
        "swap OFF = round 53's counterparty rule, exactly as it shipped");
    assert_eq!(miss_swap("Amundi S&P 500 Swap UCITS ETF", Some("Swap"), true), None,
        "(#233) swap ON = the leg is INERT and AUM5 clears every leg");
    // (round 53) sampling IS physical: VWRA-shape all-world fund ("Optimised") must pass — the old
    // literal-Full leg kept the CORE tier-0 slot empty (every big all-world fund samples).
    assert_eq!(miss("Vanguard FTSE All-World UCITS ETF USD Acc", Some(0.22), Some("Opt"), Some("Acc"), Some(42.9e9)), None);
    // (#233) …and the MISSING-DATUM half, which is the non-negotiable #5 breach the knob also
    // closes. `fetch::bf_row_meta` carries `replicationMethod` on 70% of BF rows and replication has
    // no name fallback, so `None` here means "never fetched", not "synthetic". It is bundled with
    // the half above rather than fixed unconditionally BECAUSE IT IS NOT BYTE-IDENTICAL: unlike
    // (#224)'s AUM leg, where no unknown-AUM fund reached `cores` at all, unknown-replication funds
    // demonstrably do — so an unconditional fix would move the shipped lane and non-negotiable #1
    // refuses that. The config-less default therefore KEEPS the breach on purpose; the shipped
    // tests/ci-settings.yaml lane is where it is closed.
    assert_eq!(miss_swap("Vanguard S&P 500 UCITS ETF Acc", None, false),
        Some((3, "replication unknown (needs physical)".to_string())),
        "swap OFF = a datum we never fetched still refuses, which is the breach itself");
    assert_eq!(miss_swap("Vanguard S&P 500 UCITS ETF Acc", None, true), None,
        "(#233) swap ON = missing data PASSES, non-negotiable #5");
    // the leg cannot be made inert by a knob it does not read: a fund that fails a DIFFERENT leg
    // still fails it at both settings, so a mutant returning `None` from the whole function is caught.
    assert_eq!(miss_swap("Amundi Nasdaq-100 UCITS ETF", Some("Swap"), true).map(|(leg, _)| leg), Some(0),
        "(#233) the breadth leg answers first and the knob cannot reach it");
    assert_eq!(miss("Vanguard S&P 500 UCITS ETF", Some(0.07), Some("Full"), Some("Dist"), Some(2e9)).as_deref(), Some("share class Dist (needs Acc)"));
    // (#269) the floor is two knobs now, so the LABEL is derived from the same helper the message
    // uses rather than hardcoded — under tests/ci-settings.yaml the effective floor is 5e8 and a
    // literal "€1B floor" asserts the opposite of the shipped answer. 0.3e9 refuses under BOTH
    // regimes, so only the spelling moves and the assertion stays non-vacuous either way.
    let aum_floor = hold_effective_aum_floor(
        crate::config::hold_min_aum_eur(),
        crate::config::hold_min_aum_eur_new_family(),
    );
    let lbl = hold_aum_floor_label(aum_floor);
    assert_eq!(miss("Vanguard S&P 500 UCITS ETF Acc", Some(0.07), Some("Full"), Some("Acc"), Some(0.3e9)).as_deref(),
        Some(format!("AUM €0.3B < €{lbl}B floor").as_str()));
    // (#224) a KNOWN size below the floor still refuses (line above); an UNKNOWN one now PASSES.
    // This leg used `is_some_and`, false for None, so it refused funds for data we never had —
    // non-negotiable #5, and the opposite of `growth_min_aum_etf`'s stance on the same field. The
    // old expectation was `Some("AUM unknown")`; it is replaced here rather than deleted so the
    // flip is visible in the diff. Nothing else on the leg moved: 0.3e9 is unchanged above, and a
    // fund that is otherwise sound is now hold_suitable with no size at all.
    assert_eq!(miss("Vanguard S&P 500 UCITS ETF Acc", Some(0.07), Some("Full"), Some("Acc"), None), None);
    assert_eq!(miss("Vanguard S&P 500 UCITS ETF Acc", Some(0.07), Some("Full"), Some("Acc"), Some(aum_floor)), None,
        "the floor is inclusive at exactly its own value, unchanged by the rewrite or by (#269)");
    let just_under = aum_floor - 1e6;
    assert_eq!(miss("Vanguard S&P 500 UCITS ETF Acc", Some(0.07), Some("Full"), Some("Acc"), Some(just_under)).as_deref(),
        Some(format!("AUM €{}B < €{lbl}B floor", hold_aum_floor_label(just_under)).as_str()),
        "and just under it still refuses");
    assert_ne!(hold_aum_floor_label(just_under), lbl, "(#1022) and the two sides never print the same number");

    // hold_breadth_tier: broadest (all-world/ACWI) sorts first, then the geographic sleeves
    assert_eq!(hold_breadth_tier("Vanguard FTSE All-World UCITS ETF"), 0);
    assert_eq!(hold_breadth_tier("SPDR MSCI ACWI UCITS ETF"), 0);
    assert_eq!(hold_breadth_tier("iShares Core MSCI World UCITS ETF"), 1);
    assert_eq!(hold_breadth_tier("iShares Core MSCI Emerging Markets IMI UCITS ETF"), 2);
    assert_eq!(hold_breadth_tier("Vanguard S&P 500 UCITS ETF"), 3);
    assert_eq!(hold_breadth_tier("Xtrackers MSCI Europe UCITS ETF"), 5);
    assert_eq!(hold_breadth_tier("iShares Core MSCI Japan IMI UCITS ETF"), 6);

    // (round 118) the geography rule: a REGION is a sleeve, an INDUSTRY or a STYLE is not. EM is the
    // whole point of the widening — it was structurally impossible before, at any TER or size.
    assert!(is_broad_index_name("iShares Core MSCI Emerging Markets IMI UCITS ETF"));
    assert!(is_broad_index_name("Amundi Prime Emerging Markets UCITS ETF"));
    assert!(is_broad_index_name("Xtrackers MSCI Europe UCITS ETF"));
    assert!(is_broad_index_name("Vanguard FTSE Developed World UCITS ETF"));
    assert!(!is_broad_index_name("VanEck Semiconductor UCITS ETF"));
    // (#218) THIS NAME'S VERDICT IS NOW CONFIG-DEPENDENT TOO, for `(#210)`'s reason stated just
    // below and pinned the same way: the code default is `false` and tests/ci-settings.yaml ships
    // `true`, so a knob-READING assertion would contradict itself between the two regimes CI runs.
    // The line above keeps the unconditional half — a sector fund that names no index is refused at
    // every setting, which is the invariant the sleeve does not touch.
    let sp_tech_lower = "ishares s&p 500 information technology sector ucits etf";
    assert_eq!(geo_tier_at(sp_tech_lower, 0.0, false, false, 0, 0, 0), None,
        "sleeve off -> a sector BET, still barred; round 118's rule is unchanged at the default");
    assert_eq!(geo_tier_at(sp_tech_lower, 0.0, false, true, 0, 0, 0), Some(SECTOR_TIER),
        "sleeve on -> the eleventh sleeve, the deliberate exception rather than a loosening");
    // (#210) THIS NAME'S VERDICT IS NOW CONFIG-DEPENDENT, so it is pinned with the cap passed in
    // rather than read: the code default is 0.0 and tests/ci-settings.yaml ships 0.35, and a
    // knob-reading assertion would contradict itself between the two regimes CI runs. Round 118's
    // rule is UNCHANGED at the default — a size tilt is not a geography — and the sleeve is the
    // deliberate, measured exception to it rather than a loosening of it.
    let world_small_lower = "ishares msci world small cap ucits etf";
    assert_eq!(geo_tier_at(world_small_lower, 0.0, false, false, 0, 0, 0), None, "sleeve off -> a size TILT, still barred");
    assert_eq!(geo_tier_at(world_small_lower, 0.35, false, false, 0, 0, 0), Some(SIZE_TIER), "sleeve on -> the ninth sleeve");
    assert!(!is_broad_index_name("iShares MSCI World EUR Hedged UCITS ETF"));
    assert!(!is_broad_index_name("iShares MSCI World ESG Screened UCITS ETF"));
    // (#236) config-dependent since min-vol joined FACTOR — `geo_tier` reads the sleeve knobs, and
    // tests/ci-settings.yaml ships the factor sleeve ON while the code default is OFF.
    assert_eq!(is_broad_index_name("iShares MSCI World Minimum Volatility UCITS ETF"),
        crate::config::hold_factor_sleeve(),
        "(#236) min-vol is a broad-index name EXACTLY when the factor sleeve is open");

    // the three tokens that FLIPPED: US + World-ex-US is a valid partition, so ex-US is now a sleeve.
    assert!(is_broad_index_name("SPDR MSCI World ex USA UCITS ETF"));
    // …and it must NOT inherit tier 1, which would rank an ex-US sleeve above MSCI World itself.
    assert_eq!(hold_breadth_tier("SPDR MSCI World ex USA UCITS ETF"), 4);
    assert_eq!(hold_breadth_tier("iShares MSCI ACWI ex US UCITS ETF"), 4);
    // the other superstring collision: "ftse developed europe" must not read as plain "ftse developed"
    assert_eq!(hold_breadth_tier("Vanguard FTSE Developed Europe UCITS ETF"), 5);
    // every tier the table can emit stays inside an array sized by HOLD_TIERS (this is the panic)
    for name in ["Vanguard FTSE All-World", "MSCI World", "MSCI Emerging", "S&P 500",
                 "MSCI World ex USA", "MSCI Europe", "MSCI Japan", "not an index at all"] {
        assert!((hold_breadth_tier(name) as usize) < HOLD_TIERS, "{name} tier out of range");
    }

    // (#102) the word-start matcher `hold_name_tokens` swaps in. Three properties, and the middle one
    // is why this is not whole-word matching: half of NARROW is a deliberate PREFIX.
    for (name, token) in [
        ("vaneck semiconductor ucits etf", "semiconduct"), // prefix, mid-name
        ("technology select sector spdr", "technolog"),    // prefix, first word
        ("msci world financials", "financ"),
        ("amundi nasdaq-100 ucits etf", "nasdaq"), // a hyphen is a boundary
        ("ishares msci world small cap", "small"),
    ] {
        assert!(token_at_word_start(name, token), "{token} must still disqualify {name}");
        assert!(name.contains(token), "test fixture drifted: {name} no longer contains {token}");
    }
    // the mid-word accidents the bare `contains` cannot tell from the real thing — all three of these
    // English words hide a NARROW token inside themselves, and today all three delete a core name.
    for (name, token) in [
        ("lyxor global gender equality", "quality"),
        ("msci world comparison index", "paris"),
        ("amundi devalued markets index", "value"),
    ] {
        assert!(name.contains(token), "test fixture drifted: {name} no longer contains {token}");
        assert!(!token_at_word_start(name, token), "{token} must not disqualify {name} mid-word");
    }
    // a token carrying its own separator is passed through to plain `contains` — the guard is IN the
    // token, so " pab" answers exactly what it answered before, on both sides.
    assert!(token_at_word_start("msci world pab ucits etf", " pab"));
    assert!(!token_at_word_start("xtrackers spab index", " pab"));
    assert_eq!(
        source_url("https://finance.yahoo.com/quote/{ticker}", "BTC-USD"),
        "https://finance.yahoo.com/quote/BTC-USD"
    );

    assert_eq!(headline_titles(&[serde_json::json!({"title": "flat"})]), vec!["flat"]);
    assert_eq!(headline_titles(&[serde_json::json!({"content": {"title": "nested"}})]), vec!["nested"]);
    assert!(headline_titles(&[serde_json::json!({}), serde_json::json!({"content": {}})]).is_empty());

    let ds = vec![
        NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(),
        NaiveDate::from_ymd_opt(2020, 1, 2).unwrap(),
        NaiveDate::from_ymd_opt(2020, 1, 3).unwrap(),
    ];
    let cs = vec![10.0, 20.0, 30.0];
    assert_eq!(asof(&ds, &cs, NaiveDate::from_ymd_opt(2020, 1, 2).unwrap()), Some(20.0));
    assert_eq!(asof(&ds, &cs, NaiveDate::from_ymd_opt(2019, 6, 1).unwrap()), None);
    assert_eq!(asof(&ds, &cs, NaiveDate::from_ymd_opt(2025, 1, 1).unwrap()), Some(30.0));
    // asof_avg: ±2d window over Jan-2 averages all 3 days (smooths an outlier); window with no close = None
    assert_eq!(asof_avg(&ds, &cs, NaiveDate::from_ymd_opt(2020, 1, 2).unwrap(), 2), Some(20.0));
    // splice_history: proxy bars before the listing's start are rebased so the chain is continuous
    // at the boundary (proxy 50 as-of own-first 10 -> factor 0.2), own series unchanged after it
    let pd = vec![
        NaiveDate::from_ymd_opt(2019, 12, 30).unwrap(),
        NaiveDate::from_ymd_opt(2019, 12, 31).unwrap(),
        NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(),
    ];
    let pc = vec![40.0, 45.0, 50.0];
    let (sd, sc) = splice_history(&ds, &cs, &pd, &pc).unwrap();
    assert_eq!(sd.len(), 5); // 2 prepended proxy bars (strictly < 2020-01-01) + 3 own
    assert_eq!(sc, vec![8.0, 9.0, 10.0, 20.0, 30.0]); // 40*0.2, 45*0.2, then own untouched
    assert_eq!(sd[0], pd[0]);
    assert_eq!(sd[2..], ds[..]);
    // proxy with nothing older than the listing -> None (splice adds nothing)
    assert!(splice_history(&ds, &cs, &ds, &cs).is_none());
    // proxy that doesn't reach the listing's start -> None (no rebase anchor)
    let late = vec![NaiveDate::from_ymd_opt(2020, 6, 1).unwrap()];
    assert!(splice_history(&ds, &cs, &late, &[99.0]).is_none());
    // an own first close of 0 is a dead bar, not an anchor: its factor 0 would zero every proxy bar
    assert!(splice_history(&ds, &[0.0, 20.0, 30.0], &pd, &pc).is_none());
    assert_eq!(asof_avg(&ds, &cs, NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(), 0), Some(10.0));
    assert_eq!(asof_avg(&ds, &cs, NaiveDate::from_ymd_opt(2019, 1, 1).unwrap(), 5), None);
    // (H-cov) the JEDG.L case: a ~4-year daily series must NOT report a 5Y leg. The 5Y anchor window is
    // ±365d, so `asof_avg` finds this series' earliest bars inside [target-365, target+365] and returns
    // an average — a real price under a label it never earned. Only the coverage guard blanks it; note
    // the window-entirely-before-history case above never exercised a window that STRADDLES the first
    // bar, which is why this shipped. The legs the series does cover must still fill.
    let young: Vec<NaiveDate> =
        (0..1460).map(|k| NaiveDate::from_ymd_opt(2022, 1, 1).unwrap() + Duration::days(k)).collect();
    let yc: Vec<f64> = (0..1460).map(|k| 100.0 * 1.0005_f64.powi(k)).collect();
    let yp = horizon_changes(&young, &yc, None, &BTreeMap::new(), None);
    let leg = |l: &str| yp[HORIZONS.iter().position(|(h, _)| *h == l).unwrap()].clone();
    assert!(leg("5Y").is_none(), "4y of history cannot carry a 5Y leg: {:?}", leg("5Y"));
    assert!(leg("8Y").is_none() && leg("10Y").is_none() && leg("20Y").is_none());
    // covered legs unaffected — the guard must blank the unreachable ones ONLY
    assert!(leg("1Y").is_some() && leg("2Y").is_some() && leg("6M").is_some() && leg("1W").is_some());
    // the grace is 31d, not a free horizon — but a series only 20d short of its 2Y leg keeps it,
    // which is the monthly-bar slack the guard exists to tolerate
    let near: Vec<NaiveDate> =
        (0..710).map(|k| NaiveDate::from_ymd_opt(2022, 1, 1).unwrap() + Duration::days(k)).collect();
    let nc: Vec<f64> = (0..710).map(|k| 100.0 + k as f64).collect();
    let np = horizon_changes(&near, &nc, None, &BTreeMap::new(), None);
    assert!(np[HORIZONS.iter().position(|(h, _)| *h == "2Y").unwrap()].is_some(), "20d short is within the 31d grace");
    // `life_return` — the value `picks::perf_fill` prints in the rungs the (H-cov) guard above blanks.
    // Same 4y fixture: 100 -> 100*1.0005^1459, i.e. ~+107.4% over ~3.99 years.
    let nominal = life_return(&young, &yc, None).unwrap();
    assert!((nominal - 107.36).abs() < 0.1, "whole-life cumulative return, nominal: {nominal}");
    // ...and REAL when a series is passed: the perf legs it stands in for are deflated (inflation_adjust
    // is on live), so a nominal fill would print ~25pp too high in a real column. 4y at 10%/yr = +46.41%
    // cumulative -> 2.0736/1.4641 - 1.
    let infl: BTreeMap<i32, f64> = (2022..=2025).map(|y| (y, 10.0)).collect();
    let real = life_return(&young, &yc, Some(&infl)).unwrap();
    assert!((real - 41.63).abs() < 0.1, "deflated by the record's own span: {real}");
    // guards mirror life_cagr: junk first close and <6mo of record both yield None, never a number
    assert!(life_return(&young, &vec![0.0; 1460], None).is_none());
    let stub_d = &young[..30];
    assert!(life_return(stub_d, &yc[..30], None).is_none(), "<6mo is not a 'life'");
    // (#507) young_return covers exactly that gap: under 6 months only, not annualised, one bar = 0
    let r = young_return(stub_d, &yc[..30]).unwrap();
    assert!((r - (yc[29] / yc[0] - 1.0) * 100.0).abs() < 1e-9, "{r}");
    assert_eq!(young_return(&young, &yc), None, "6mo+ is life_cagr's");
    assert_eq!(young_return(&young[..1], &yc[..1]), Some(0.0), "day 0 is listed");
    assert_eq!(young_return(stub_d, &vec![0.0; 30]), None, "junk first close");
    // backtest_quote on a synthetic rising MONTHLY series (cadence=12): the cadence window math must
    // still populate volatility (from monthly returns) and put a monotone climber at the top of its
    // range. Guards the long-horizon path against a zero/oversized window silently nulling the metrics.
    let mdates: Vec<NaiveDate> =
        (0..60).map(|m| NaiveDate::from_ymd_opt(2015, 1, 1).unwrap() + chrono::Duration::days(30 * m)).collect();
    let mcloses: Vec<f64> = (0..60).map(|m| 100.0 * 1.01_f64.powi(m)).collect();
    let mq = backtest_quote("X", &mdates, &mcloses, &[], mdates.len() - 1, 12, &BTreeMap::new());
    assert!(mq.volatility_pct.is_some());
    assert!(mq.range_pct > 90.0); // rising every bar -> sits at its range high
    // (#223) …and `underwater_yrs` stays None on a MONTHLY run (non-negotiable #1). A monotone riser
    // would fill Some(0.0) the instant the guard were dropped, so this kills the guard-removal mutant outright.
    assert_eq!(mq.underwater_yrs, None, "a monthly run leaves it unfilled (non-negotiable #1)");
    // (#1277) ...while its ten-year twins fill at every cadence: 60 monthly bars is five years exactly
    assert_eq!(mq.underwater_yrs_10y, Some(0.0), "a monthly run fills the ten-year twin");
    assert!(mq.trend_r2_10y.is_some_and(|r| r > 0.999), "a 1%/bar riser is a straight log line");
    let short = backtest_quote("X", &mdates, &mcloses, &[], mdates.len() - 2, 12, &BTreeMap::new());
    assert_eq!((short.trend_r2_10y, short.underwater_yrs_10y), (None, None), "59 bars is under five years");
    // (#3j) whole-life CAGR over the SAME `[..=as_of]` slice. THE anti-inert assert: while this stayed
    // None, `use_life_cagr` fell back to the leg in every backtest and any measurement of it would have
    // reported "no change" — a broken knob that looks like a safe flip. 1%/bar over 59 30-day bars
    // (~4.85y) compounds to ~12.9%/yr.
    assert!((mq.life_cagr.expect("backtest_quote must fill life_cagr") - 12.88).abs() < 0.1);
    // and the guards that keep an IPO week from annualizing into nonsense
    assert!(life_cagr(&mdates[..3], &mcloses[..3]).is_none(), "under 6 months of history -> None");
    let mut zero_start = mcloses.clone();
    zero_start[0] = 0.0;
    assert!(life_cagr(&mdates, &zero_start).is_none(), "non-positive first close has no growth factor");
    assert!(life_cagr(&[], &[]).is_none());

    // (#80) The 1-month window inside `backtest_quote` is `cadence / 12`, and a DAILY run is the only
    // cadence that can tell that apart from `cadence % 12`: 252 / 12 = 21 sessions, while 252 % 12 = 0
    // clamps to a single bar. Everything else here runs `mq` at cadence 12, where both spellings are 1.
    //
    // Nothing else can catch it either. `max_daily_1m` is read by ONE gate, `growth_max_daily_1m`, which
    // ships at 0.0 — so the field reaches no golden and a collapsed window is invisible end to end.
    // Graded 2026-08-19: `/` -> `%` and `/` -> `*` both MISSED until these asserts existed.
    //
    // TWO spikes, and they are doing different jobs: the window has to be pinned from BOTH sides. The
    // late one fails any arithmetic that shrinks the window (`% 12` -> 0 -> one bar); the early one
    // fails anything that widens it, and `* 12`, `+ 12` and `- 12` all widen past this series and would
    // otherwise land on the same answer as the correct expression.
    let ddates: Vec<NaiveDate> =
        (0..40).map(|d| NaiveDate::from_ymd_opt(2020, 1, 1).unwrap() + chrono::Duration::days(d)).collect();
    let mut dcloses = vec![100.0f64];
    for i in 1..40 {
        let step = match i {
            5 => 1.50,  // +50%, 34 bars from the end: OUTSIDE the window, must not be seen
            30 => 1.20, // +20%, 9 bars from the end: INSIDE it, must be
            _ => 1.001,
        };
        dcloses.push(dcloses[i - 1] * step);
    }
    let dq = backtest_quote("X", &ddates, &dcloses, &[], ddates.len() - 1, 252, &BTreeMap::new());
    let worst = dq.max_daily_1m.expect("a daily backtest_quote must fill max_daily_1m");
    assert!((worst - 20.0).abs() < 1e-6, "the window is the LAST 21 sessions, not one and not all: {worst}");
    // (#223) the OTHER half of the cadence guard: a DAILY run fills `underwater_yrs` because
    // `cadence == 252` admits it. Both live `fetch.rs` call
    // sites depend on exactly this, and `growth_underwater_weight` docks the live screen off it.
    // `dcloses` only ever steps UP, so a filled stat is Some(0.0) and an unfilled one is None —
    // which is what makes this a kill rather than a tautology.
    assert_eq!(dq.underwater_yrs, Some(0.0), "the daily path fills underwater_yrs unconditionally");

    // (#88) the anchor map has to REACH the legs, and an empty one has to leave them exactly where they
    // were. Both halves are the finding: the empty map is what every golden and every fitted receipt
    // was measured under, and the live tool has been reading `1M: 15` against that map's default 30 —
    // the same `return_1m` feeding the 1M-knife gate, and the same shape one rung up at `1Y: 182` vs 90.
    // Four years of daily bars with ONE spike placed so the two windows straddle it: averaging over
    // ±30d around the anchor swallows it, an exact-day anchor (`1M: 0`, the spelling ci-settings
    // already ships for `1D`) reads it whole.
    let adates: Vec<NaiveDate> =
        (0..1500).map(|d| NaiveDate::from_ymd_opt(2020, 1, 1).unwrap() + chrono::Duration::days(d)).collect();
    // (#263) the baseline alternates by 1e-9 instead of being vec![100.0; 1500]: a perfectly constant
    // series is a 4-year PLATEAU, and `flat_run_max_years` (shipped 2.0) would trim it before this test
    // could read a leg. Same precaution, same reason, as the splice note at fetch.rs — synthetic data
    // has to stay under the data-cleaning bars on purpose. The perturbation is 11 orders below the
    // spike this test measures, so both assertions below are unchanged.
    let mut acloses: Vec<f64> = (0..1500).map(|d| 100.0 + f64::from(d % 2) * 1e-9).collect();
    let anchor = 1500 - 1 - 30; // the bar exactly one 30-day "month" back
    acloses[anchor] = 150.0;
    let i1m = HORIZONS.iter().position(|(l, _)| *l == "1M").unwrap();
    let wide = backtest_quote("X", &adates, &acloses, &[], adates.len() - 1, 252, &BTreeMap::new());
    let tight = backtest_quote("X", &adates, &acloses, &[], adates.len() - 1, 252, &[("1M".to_string(), 0)].into_iter().collect());
    let (w, t) = (wide.perf[i1m].clone().unwrap().1, tight.perf[i1m].clone().unwrap().1);
    assert!(w.abs() < 1.0, "±30d smooths the spike away, which is what the default does: {w}");
    assert!((t + 33.33).abs() < 0.1, "an exact-day anchor lands ON the spike — the map reached the leg: {t}");
    // and OFF is the old hardcoded map, byte for byte, on every leg
    assert_eq!(wide.perf, backtest_quote("X", &adates, &acloses, &[], adates.len() - 1, 252, &BTreeMap::new()).perf);

    // (#41) month-end resampling: a DAILY series and the MONTHLY series of the same months must produce
    // the SAME returns through this one fn — that equality IS the train==serve claim the live skip rests
    // on, since fetch hands it daily bars and the backtest hands it monthly ones.
    let daily_d: Vec<NaiveDate> = (0..3)
        .flat_map(|m| (1..=3).map(move |day| NaiveDate::from_ymd_opt(2024, m + 1, day).unwrap()))
        .collect();
    let daily_c = vec![10.0, 11.0, 12.0, 20.0, 21.0, 24.0, 30.0, 33.0, 36.0]; // month-ends: 12, 24, 36
    let monthly_d: Vec<NaiveDate> = (0..3).map(|m| NaiveDate::from_ymd_opt(2024, m + 1, 28).unwrap()).collect();
    let from_daily = monthly_returns_tail(&daily_d, &daily_c, 36);
    let from_monthly = monthly_returns_tail(&monthly_d, &[12.0, 24.0, 36.0], 36);
    assert_eq!(from_daily.len(), 2, "3 month-ends -> 2 returns");
    assert!((from_daily[0] - 100.0).abs() < 1e-9, "12 -> 24 is +100%");
    assert!((from_daily[1] - 50.0).abs() < 1e-9, "24 -> 36 is +50%");
    assert_eq!(from_daily, from_monthly, "daily and monthly inputs must resample identically");
    assert_eq!(monthly_returns_tail(&daily_d, &daily_c, 1).len(), 1, "k caps the tail");
    assert!(monthly_returns_tail(&[], &[], 36).is_empty());

    // corr_tail: aligned on the tail, 12 months of evidence required, flat series unjudgeable.
    let up: Vec<f64> = (0..14).map(|i| i as f64).collect();
    let down: Vec<f64> = (0..14).map(|i| -(i as f64)).collect();
    assert!((corr_tail(&up, &up).unwrap() - 1.0).abs() < 1e-9);
    assert!((corr_tail(&up, &down).unwrap() + 1.0).abs() < 1e-9);
    assert!(corr_tail(&up[..11], &down[..11]).is_none(), "under 12 overlapping months = no verdict");
    assert!(corr_tail(&[7.0; 13], &up).is_none(), "a flat series correlates with nothing");

    // (#1199) beta: cov / var of the index, on the shared tail, 24 months of evidence required
    let mkt: Vec<f64> = (0..30).map(|i| ((i * 7) % 11) as f64 - 5.0).collect();
    let twice: Vec<f64> = mkt.iter().map(|m| 1.0 + 2.0 * m).collect();
    assert!((beta(&twice, &mkt).unwrap() - 2.0).abs() < 1e-9, "a name moving 2x the index reads 2");
    assert!((beta(&twice[4..], &mkt).unwrap() - 2.0).abs() < 1e-9, "unequal lengths pair the newest months");
    assert!((beta(&[3.0; 30], &mkt).unwrap()).abs() < 1e-9, "a flat name reads 0");
    let late: Vec<f64> = mkt[6..].iter().map(|m| -m).collect();
    assert!((beta(&late, &mkt).unwrap() + 1.0).abs() < 1e-9, "24 shared months is enough");
    assert!(beta(&late[1..], &mkt).is_none(), "23 shared months is no verdict");
    assert!(beta(&twice, &[1.0; 30]).is_none(), "a flat index has no beta");

    // decorrelate_keep: drops the SECOND COPY of a bet, keeps everything else. The comparison is on
    // SIGNED rho, not |rho| — an anti-correlated name is diversification, not redundancy, so `down`
    // survives next to `up`. That is deliberate and matches the CORR-CAP probe that measured the knee.
    let twin: Vec<f64> = up.iter().map(|x| x * 2.0 + 1.0).collect(); // rho(up, twin) == 1
    let zigzag: Vec<f64> = (0..14).map(|i| if i % 2 == 0 { 1.0 } else { -1.0 }).collect(); // rho ~ -0.12
    let trails: Vec<&[f64]> = vec![&up, &twin, &down, &zigzag, &[]];
    assert_eq!(
        decorrelate_keep(&trails, 10, 0.9),
        vec![0, 2, 3, 4],
        "twin dropped; anti-correlated, uncorrelated and no-trail rows all kept"
    );
    assert_eq!(decorrelate_keep(&trails, 2, 0.9), vec![0, 2], "n bounds how many survive");
    // A name with NO trail is unjudgeable, and an unjudgeable pair never blocks — a brake may only act
    // on evidence. Two empty trails must therefore BOTH survive, not collapse into one.
    assert_eq!(decorrelate_keep(&[&[], &[]], 10, 0.9), vec![0, 1]);

    // (#75) pct_floor: the cut point BOTH value-brake sites compare against. Truncating index into the
    // sorted cohort, so p% of the cohort sits strictly below the returned floor and the floor itself is
    // KEPT by callers (`< floor` rejects) — the boundary `drop_bottom_book` already uses.
    let cohort = || vec![50.0, 10.0, 40.0, 20.0, 30.0]; // deliberately unsorted: the fn owns the sort
    assert_eq!(pct_floor(cohort(), 40.0), Some(30.0), "40% of 5 = index 2 of the sorted cohort");
    assert_eq!(pct_floor(cohort(), 25.0), Some(20.0), "1.25 truncates to index 1, never rounds up");
    assert_eq!(pct_floor(cohort(), 100.0), Some(50.0), "index clamps to the last element, no panic");
    // Both off-switches return None, and they mean the same thing to a caller: cut nothing. An empty
    // cohort must NOT be read as "everything is below the floor" — that would empty the table on the
    // one input where there is no evidence at all.
    assert_eq!(pct_floor(cohort(), 0.0), None, "0 = off");
    assert_eq!(pct_floor(cohort(), -5.0), None, "a negative percentile is off, not an inverted gate");
    assert_eq!(pct_floor(Vec::new(), 40.0), None, "nobody carries the factor -> no floor, cut nothing");
    // total_cmp, not partial_cmp().unwrap(): one NaN in a cohort must not panic the whole run.
    assert_eq!(pct_floor(vec![f64::NAN, 1.0, 2.0], 50.0), Some(2.0), "NaN sorts last and cannot panic");
    // fund_as_of point-in-time join: latest row FILED on/before the cutoff, NEVER a future filing
    // (the look-ahead guard). Rows out of order on purpose to prove order-independence. (#676) Each row
    // carries its fiscal year end, because `fund_factors` finds the row `yrs` back by period end.
    let frows = vec![
        FundRow { filed: NaiveDate::from_ymd_opt(2022, 2, 1).unwrap(), period_end: NaiveDate::from_ymd_opt(2021, 12, 31).unwrap(), revenue: Some(200.0), roe: Some(18.0), ..Default::default() },
        FundRow { filed: NaiveDate::from_ymd_opt(2020, 2, 1).unwrap(), period_end: NaiveDate::from_ymd_opt(2019, 12, 31).unwrap(), revenue: Some(100.0), ..Default::default() },
        FundRow { filed: NaiveDate::from_ymd_opt(2021, 2, 1).unwrap(), period_end: NaiveDate::from_ymd_opt(2020, 12, 31).unwrap(), revenue: Some(150.0), roe: Some(12.0), ..Default::default() },
    ];
    // cutoff between the 2021 and 2022 filings -> sees 2021, NOT the unfiled 2022 (no look-ahead)
    assert_eq!(fund_as_of(&frows, NaiveDate::from_ymd_opt(2021, 6, 1).unwrap()).unwrap().revenue, Some(150.0));
    assert_eq!(fund_as_of(&frows, NaiveDate::from_ymd_opt(2023, 1, 1).unwrap()).unwrap().revenue, Some(200.0)); // after all -> latest
    assert!(fund_as_of(&frows, NaiveDate::from_ymd_opt(2019, 1, 1).unwrap()).is_none()); // before any filing -> nothing public
    assert_eq!(fund_as_of(&frows, NaiveDate::from_ymd_opt(2021, 2, 1).unwrap()).unwrap().revenue, Some(150.0)); // exact filing date visible (<=)
    // fund_factors: revenue 100 -> 200 over 2y (filed 2020 vs 2022) = ~41.4%/yr CAGR, all as-of (no
    // look-ahead). margin/eps None here (rows carry only revenue) -> a premium/absent field stays neutral.
    let ff = fund_factors(&frows, NaiveDate::from_ymd_opt(2022, 3, 1).unwrap(), 2);
    assert!((ff.rev_cagr.unwrap() - 41.42).abs() < 0.1); // sqrt(2)-1 ≈ 41.4%/yr
    assert!(ff.op_margin.is_none() && ff.eps_growth.is_none()); // absent fields -> None, never a garbage value
    assert!(fund_factors(&frows, NaiveDate::from_ymd_opt(2020, 6, 1).unwrap(), 2).rev_cagr.is_none()); // no row 2y before -> None
    // as-of roe: the level rides the same fund_as_of look-ahead guard — a cutoff between the 2021
    // and 2022 filings sees 12.0, NEVER the unfiled 18.0; after both, the latest level.
    assert_eq!(ff.roe, Some(18.0));
    assert_eq!(fund_factors(&frows, NaiveDate::from_ymd_opt(2021, 6, 1).unwrap(), 2).roe, Some(12.0));
    // default_anchor_half: window widens with horizon length; 1D exact
    assert_eq!(default_anchor_half(1), 0);
    assert_eq!(default_anchor_half(7), 7);
    assert_eq!(default_anchor_half(365), 90);
    assert_eq!(default_anchor_half(3650), 365);
    // real_pct: 0% cumulative inflation = unchanged; flat nominal under +10% inflation = ~-9% real
    assert_eq!(real_pct(100.0, 0.0), 100.0);
    assert!((real_pct(0.0, 10.0) - (-9.0909091)).abs() < 1e-4);
    assert!((real_pct(50.0, 10.0) - 36.3636363).abs() < 1e-4); // +50% nominal, +10% infl -> ~+36% real
    assert_eq!(slice_since(&ds, &cs, 1), vec![20.0, 30.0]);
    assert!(slice_since(&[], &[], 5).is_empty());
    // cagr: no span to annualize over -> the cumulative passes through unchanged
    assert_eq!(cagr(12.0, 0.0), 12.0);

    // intraday: bar-count back. 7 bars, last=110. 1 bar back=105 -> +4.76%; 6 bars back=100 -> +10%
    let ics = vec![100.0, 101.0, 102.0, 103.0, 104.0, 105.0, 110.0];
    assert!((intraday_pct(&ics, 1).unwrap() - (110.0 - 105.0) / 105.0 * 100.0).abs() < 1e-9);
    assert!((intraday_pct(&ics, 6).unwrap() - 10.0).abs() < 1e-9);
    assert_eq!(intraday_pct(&ics, 12), None); // only 7 bars -> 12 back unavailable
    assert_eq!(intraday_changes(&ics)[2], None); // 12h slot n/a (short history)
    assert!(intraday_changes(&ics)[0].is_some()); // 1h slot present

    // turnover: avg of close*volume over last n, zero-volume days skipped; None if all zero/empty
    assert_eq!(avg_turnover(&[10.0, 20.0], &[100.0, 200.0], 30), Some((1000.0 + 4000.0) / 2.0));
    assert_eq!(avg_turnover(&[10.0, 20.0], &[0.0, 200.0], 30), Some(4000.0)); // zero-vol day skipped
    assert_eq!(avg_turnover(&[], &[], 30), None);
    assert_eq!(avg_turnover(&[10.0], &[0.0], 30), None); // no usable turnover
    // avg_volume: crypto notional volume used raw (no ×close), zero days skipped
    assert_eq!(avg_volume(&[100.0, 0.0, 300.0], 30), Some(200.0));
    assert_eq!(avg_volume(&[0.0], 30), None);

    // volatility: stdev of daily % returns. Steady +1%/day -> 0 stdev; alternating moves -> >0
    assert!(volatility_pct(&[100.0, 101.0, 102.01, 103.0301], 30).unwrap() < 1e-9); // ~0 (float dust)
    assert!(volatility_pct(&[100.0, 110.0, 100.0, 110.0], 30).unwrap() > 0.0);
    assert_eq!(volatility_pct(&[100.0], 30), None); // too few sessions
    assert!(volatility_pct(&[100.0, 110.0, 99.0], 30).is_some()); // two returns are enough

    // (r39) downside deviation: the SAME walk as volatility_pct with only the down-moves counted.
    // A monotonic riser has real vol (its up-steps vary) but zero downside — that gap IS the term's
    // whole thesis, so pin it: if the filter ever stops discriminating, these two collapse together.
    let riser = [100.0, 110.0, 115.0, 130.0];
    assert!(volatility_pct(&riser, 30).unwrap() > 0.0);
    assert_eq!(downside_deviation_pct(&riser, 30), Some(0.0)); // never down -> no downside measured
    // one −10% move in 3 periods: RMS over ALL periods = sqrt(100/3), NOT sqrt(100/1) — the
    // all-periods denominator is what stops a name with few down bars flattering itself.
    let dip = [100.0, 110.0, 99.0, 108.9];
    assert!((downside_deviation_pct(&dip, 30).unwrap() - (100.0_f64 / 3.0).sqrt()).abs() < 1e-9);
    assert!(downside_deviation_pct(&dip, 30).unwrap() < volatility_pct(&dip, 30).unwrap());
    assert_eq!(downside_deviation_pct(&[100.0], 30), None); // same too-few guard as its twin
    assert!(downside_deviation_pct(&[100.0, 110.0, 99.0], 30).is_some());
    // (#860) Known answers, where the bounds above leave the arithmetic free: a sign, the x100 or either
    // mean's divisor could flip and all of them still held. Returns 2,4,4,4,5,5,7,9 have mean 5 and a
    // POPULATION stdev of exactly 2 (squared deviations sum to 32, over 8, not 7).
    let mut steps = vec![100.0_f64];
    for r in [2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0] {
        let next = steps[steps.len() - 1] * (1.0 + r / 100.0);
        steps.push(next);
    }
    assert!((volatility_pct(&steps, 30).unwrap() - 2.0).abs() < 1e-9);
    // The window is the last n RETURNS, so a -90% bar in front of the eight sits outside it at n = 8
    // (one return fewer reads 1.76, one more reads the crash).
    let mut crash = vec![1000.0];
    crash.extend_from_slice(&steps);
    assert!((volatility_pct(&crash, 8).unwrap() - 2.0).abs() < 1e-9);
    assert_eq!(volatility_pct(&[100.0, 110.0], 30), None, "one return is no stdev");
    assert_eq!(downside_deviation_pct(&[100.0, 110.0], 30), None);
    // The twin reads the same window: +10, -10, +10 at n = 3, the crash outside it.
    let dip_after_crash = [1000.0, 100.0, 110.0, 99.0, 108.9];
    assert!((downside_deviation_pct(&dip_after_crash, 3).unwrap() - (100.0_f64 / 3.0).sqrt()).abs() < 1e-9);

    // (#97) the same asset, measured on monthly bars, prints ~sqrt(21) = 4.6x the daily figure — and
    // every knob reading this field is an ABSOLUTE threshold, so that scale is not a wash.
    let v = 6.0; // a monthly-bar stdev
    assert!((daily_equivalent(v, 12, true) - v / (252.0_f64 / 12.0).sqrt()).abs() < 1e-12);
    assert!((daily_equivalent(v, 12, true) - 1.309).abs() < 1e-3, "{}", daily_equivalent(v, 12, true));
    // the finding's ~4.6x, stated as the ratio it actually is.
    assert!(((v / daily_equivalent(v, 12, true)) - 4.583).abs() < 1e-3);
    // LIVE IS BIT-IDENTICAL AT EITHER SETTING: cadence 252 gives a factor of exactly 1.0.
    assert_eq!(daily_equivalent(v, 252, true), v);
    assert_eq!(daily_equivalent(v, 252, false), v);
    // OFF leaves a non-daily run untouched too — that is the shipped lane the goldens pin.
    assert_eq!(daily_equivalent(v, 12, false), v);
    // what it costs the cap: a 15%/yr CAGR on this name reads sharpe 2.5 on raw monthly bars and
    // 11.5 once restated — the first is nowhere near `sharpe_cap: 15`, the second is close enough
    // that the live path clamps names the run that fitted the cap never clamped.
    assert!((15.0 / v - 2.5).abs() < 1e-9);
    assert!((15.0 / daily_equivalent(v, 12, true) - 11.456).abs() < 1e-3);

    // (P4) worst — largest — single-bar move. Not a dispersion: `riser` has three EQUAL-looking steps
    // whose percentages differ, and the answer is the biggest of them, +13.0434…%, not their spread.
    assert!((max_daily_pct(&riser, 30).unwrap() - (15.0 / 115.0 * 100.0)).abs() < 1e-9);
    // ONE return is enough (a stdev needs two), so the guard is emptiness, not `len() < 2`.
    assert_eq!(max_daily_pct(&[100.0, 105.0], 30), Some(5.0));
    assert_eq!(max_daily_pct(&[100.0], 30), None); // one close = zero returns
    assert_eq!(max_daily_pct(&[], 30), None);
    // the window really is the LAST n returns: n=1 must not see the +50% that fell out of it
    assert_eq!(max_daily_pct(&[100.0, 150.0, 153.0], 1), Some(2.0));
    // a name that only fell still HAS a biggest move — the least-negative one, not None and not 0
    assert!((max_daily_pct(&[100.0, 90.0, 81.0], 30).unwrap() + 10.0).abs() < 1e-9);

    // (#1136) the same swing in both windows reads 1.0; a calm year then a wild one reads far above it
    assert_eq!(vol_change(&[100.0, 110.0, 100.0, 110.0, 100.0], 2), Some(1.0));
    assert!(vol_change(&[100.0, 101.0, 100.0, 110.0, 100.0], 2).is_some_and(|v| v > 5.0));
    // two windows need 2n+1 closes; at 2n the earlier one is short
    assert_eq!(vol_change(&[100.0, 110.0, 100.0, 110.0, 100.0, 110.0], 3), None);
    // a flat earlier window is a zero divisor
    assert_eq!(vol_change(&[100.0, 100.0, 100.0, 110.0, 100.0], 2), None);

    assert_eq!(pct_cell(Some(&("€10.00".to_string(), 5.0))), "+5.0%");
    assert_eq!(pct_cell(None), "n/a");

    // dividends: sum within window; None when history doesn't cover it; EUR via rate
    let ddates = vec![
        NaiveDate::from_ymd_opt(2022, 1, 1).unwrap(),
        NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(), // ~2y of history
    ];
    let divs = vec![
        (NaiveDate::from_ymd_opt(2022, 3, 1).unwrap(), 1.0),
        (NaiveDate::from_ymd_opt(2023, 9, 1).unwrap(), 2.0),
    ];
    assert_eq!(dividends_in_window(&divs, &ddates, 365), Some(2.0)); // only the 2023 one is <1y back
    assert_eq!(dividends_in_window(&divs, &ddates, 1825), None); // 5y not covered by ~2y history
    let sums = dividend_sums(&divs, &ddates, Some(2.0)); // rate 2.0 -> EUR
    assert_eq!(sums[0], Some(4.0)); // 1Y: 2.0 * 2.0
    assert_eq!(sums[1], None); // 5Y short history
    assert_eq!(dividend_sums(&divs, &ddates, Some(3.0))[0], Some(6.0)); // a product: 2.0 + 3.0 would read 5
    // (#1145) no FX rate -> no EUR sum, even where the window is covered
    assert_eq!(dividend_sums(&divs, &ddates, None), vec![None; DIV_HORIZONS.len()]);
    // yield: 1Y €4 paid / 1yr / €40 price = 10%; 5Y short -> None; no price -> all None
    let yields = dividend_yields(&sums, Some(40.0));
    assert!((yields[0].unwrap() - 10.0).abs() < 1e-9);
    assert_eq!(yields[1], None);
    assert_eq!(dividend_yields(&sums, None)[0], None);

    assert_eq!(name_of(&serde_json::json!({"shortName": "Apple Inc."}), "AAPL"), "Apple Inc.");
    assert_eq!(name_of(&serde_json::json!({"longName": "NVIDIA Corp"}), "NVDA"), "NVIDIA Corp");
    assert_eq!(name_of(&serde_json::json!({}), "BTC-USD"), "BTC-USD");
    assert_eq!(name_of(&Value::Null, "MSFT"), "MSFT");
    // both present -> longName wins (the real ETF name, not the truncated registrant shortName)
    assert_eq!(
        name_of(&serde_json::json!({"shortName": "ISHARES III PLC", "longName": "iShares Core MSCI World UCITS ETF"}), "IWDA.L"),
        "iShares Core MSCI World UCITS ETF"
    );

    let one = Some(1.0);
    assert_eq!(ca_base_rate(2.1, one, 0.0, Some(2.5)), Some(2.1)); // Série F
    assert!((ca_base_rate(2.1, one, 1.0, Some(3.5)).unwrap() - 3.1).abs() < 1e-9); // Série E
    assert_eq!(ca_base_rate(3.0, one, 1.0, Some(3.5)), Some(3.5)); // capped
    assert_eq!(ca_base_rate(-2.0, one, 1.0, Some(3.5)), Some(0.0)); // floored
    // Série B: multiplicative (`0,60 × TBA`) and uncapped. A spread/cap pair cannot express this,
    // which is why `mult` exists.
    assert!((ca_base_rate(2.49, Some(0.60), 0.0, None).unwrap() - 1.494).abs() < 1e-9);
    // Série A: IGCP publishes no formula -> None, never a substituted number.
    assert_eq!(ca_base_rate(2.49, None, 0.0, None), None);

    // (CA) THE RECEIPT for the multiplicative base: IGCP's own 2026 Série B sheet publishes
    // 3.30020% / 3.19460% / 3.18260% gross, premium included. Those must fall out of
    // `0.60 × E3 + 2.00` at the Euribor 3M actually observed in Feb-Apr 2026. If someone "tidies"
    // mult away into a spread, these three stop reconciling and this test says so.
    for (e3, published) in [(2.167, 3.30020), (1.991, 3.19460), (1.971, 3.18260)] {
        let rate = ca_base_rate(e3, Some(0.60), 0.0, None).unwrap() + ca_premium(&[(1, 2.00)], 1);
        assert!((rate - published).abs() < 5e-4, "Série B {e3} -> {rate}, IGCP says {published}");
    }

    // (CA) premium bands: the last band that has started wins; year 1 is bare base.
    let f_bands = &[(2, 0.25), (6, 0.50), (10, 1.00), (12, 1.50), (14, 1.75)][..];
    let got: Vec<f64> = [1, 2, 5, 6, 9, 10, 11, 12, 13, 14, 15].iter().map(|y| ca_premium(f_bands, *y)).collect();
    assert_eq!(got, vec![0.0, 0.25, 0.25, 0.50, 0.50, 1.00, 1.00, 1.50, 1.50, 1.75, 1.75]);
    // the two-tier model this replaced returned 0.50 from year 6 on, so year 10+ was understated
    // by up to 1.25pp/yr — that is the whole reason `premium` is a slice.
    assert_eq!(ca_premium(&[(2, 0.50), (3, 0.75), (4, 1.00), (8, 1.25), (9, 1.50), (10, 2.50)], 10), 2.50);
    assert_eq!(ca_premium(&[], 5), 0.0); // Série A has no published ladder -> no premium invented

    // CA cumulative gain: yr1 = base only; compounds with premium thereafter
    let f = &[(2, 0.25), (6, 0.50)][..];
    assert!((ca_cumulative_gain(2.1, f, 1) - 2.1).abs() < 1e-9); // yr1 = base
    // 2yr: (1.021)(1.0235) - 1 = 0.0449935 -> 4.49935%
    assert!((ca_cumulative_gain(2.1, f, 2) - 4.49935).abs() < 1e-4);
    assert_eq!(ca_cumulative_gain(2.0, &[(2, 0.5), (6, 1.0)], 0), 0.0); // no holding -> no gain

    // (CA) E is the CONTROL for the band rewrite: its last band runs to the end, so every cell it
    // printed before must be unchanged. F is the one that moves — its ladder climbs to +1.75 and
    // the old pair stopped at +0.50, so only its 20Y was wrong. At E3 2.49 (base 3.49 / 2.49):
    // The two-tier model the bands replaced, verbatim, so the rewrite can be diffed against it
    // instead of against display strings — hardcoding "+38.0%" would only pin whatever Euribor
    // happened to print that day, and the cell rounds either side of .05 depending on it.
    let two_tier = |base: f64, early: f64, late: f64, years: i64| {
        let mut factor = 1.0;
        for y in 1..=years {
            let p = if y >= 6 { late } else if y >= 2 { early } else { 0.0 };
            factor *= 1.0 + (base + p) / 100.0;
        }
        (factor - 1.0) * 100.0
    };
    // E is the CONTROL: its last band runs to the end, so the rewrite must be a no-op for it at
    // EVERY base and horizon, not just today's.
    let e = &CA_SERIES.iter().find(|s| s.name == "E").unwrap().premium;
    for base in [0.0, 1.25, 3.49, 3.5] {
        for years in [1, 2, 5, 8, 20, 30] {
            let (new, old) = (ca_cumulative_gain(base, e, years), two_tier(base, 0.50, 1.00, years));
            assert!((new - old).abs() < 1e-9, "E moved at base {base} / {years}Y: {new} vs {old}");
        }
    }
    // F is the one that CHANGES, and only where the real ladder outgrows two tiers: identical
    // through year 9, strictly higher from year 10 once +1.00/+1.50/+1.75 kick in.
    let ff = &CA_SERIES.iter().find(|s| s.name == "F").unwrap().premium;
    for years in 1..=9 {
        let (new, old) = (ca_cumulative_gain(2.49, ff, years), two_tier(2.49, 0.25, 0.50, years));
        assert!((new - old).abs() < 1e-9, "F must be unchanged at {years}Y: {new} vs {old}");
    }
    for years in 10..=20 {
        assert!(ca_cumulative_gain(2.49, ff, years) > two_tier(2.49, 0.25, 0.50, years), "F must rise at {years}Y");
    }
    // and the SIZE of it, near the base the shipped table was printed on. Deliberately a gap and
    // not two display strings: the printed base is rounded, so "+77.6%" vs "+77.7%" turns on a
    // Euribor decimal the table never shows. The gap is ~21 points because the old model froze F's
    // premium at +0.50 for the decade it actually spends climbing to +1.75.
    let gap = ca_cumulative_gain(2.49, ff, 20) - two_tier(2.49, 0.25, 0.50, 20);
    assert!((20.0..23.0).contains(&gap), "F 20Y understated by ~21 points, got {gap}");
    // D and E are the same product by law (Portaria 329-A/2017 kept D's financial conditions);
    // only the subscription channel differed. Divergence here means an unsourced edit.
    let d = &CA_SERIES.iter().find(|s| s.name == "D").unwrap().premium;
    assert_eq!(d, e);

    let series: BTreeMap<i32, f64> = [(2018, 1.0), (2019, 2.0), (2020, 3.0)].into();
    let (ly, lv) = inflation_summary(&series);
    assert_eq!(ly, Some(2020));
    assert_eq!(lv, Some(3.0));
    assert_eq!(inflation_summary(&BTreeMap::new()), (None, None));

    // compounded: last 2 = (1.02)(1.03)-1 = 5.06%; exactly-len = full product
    assert!((inflation_compounded(&series, 2).unwrap() - 5.06).abs() < 1e-9);
    assert!((inflation_compounded(&series, 3).unwrap() - (1.01 * 1.02 * 1.03 - 1.0) * 100.0).abs() < 1e-9);
    // 1yr slack (level->YoY always loses the earliest in-window year): a 4Y ask off 3 rates renders;
    // >=2 short -> None, so a far-too-long horizon isn't faked from a short span
    assert!((inflation_compounded(&series, 4).unwrap() - (1.01 * 1.02 * 1.03 - 1.0) * 100.0).abs() < 1e-9);
    assert_eq!(inflation_compounded(&series, 5), None); // 3 rates, ask 5 -> n/a
    assert_eq!(inflation_compounded(&series, 10), None);
    assert_eq!(inflation_compounded(&BTreeMap::new(), 5), None);

    // BLS CPI-U parse: index level -> YoY %. 2025 = (103/100-1)*100 = 3%; 2024 has no 2023
    // pair -> absent; M13 (annual avg) skipped without crashing.
    let bls = serde_json::json!({"Results":{"series":[{"data":[
        {"year":"2024","period":"M12","value":"100.0"},
        {"year":"2025","period":"M12","value":"103.0"},
        {"year":"2025","period":"M13","value":"999.0"}
    ]}]}});
    let us = parse_bls_cpi(&bls);
    assert!((us[&2025] - 3.0).abs() < 1e-9);
    assert!(!us.contains_key(&2024)); // no prior-year same month to compare
    assert_eq!(parse_bls_cpi(&serde_json::json!({})), BTreeMap::new());

    assert_eq!(fmt_duration(Duration::days(14)), "2w");
    assert_eq!(fmt_duration(Duration::days(400)), "1Y");
    assert_eq!(fmt_duration(Duration::seconds(90)), "1m");

    let dd = vec![
        NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
        NaiveDate::from_ymd_opt(2024, 1, 2).unwrap(),
        NaiveDate::from_ymd_opt(2024, 1, 3).unwrap(),
    ];
    assert_eq!(trend_streak(&dd, &[10.0, 11.0, 12.0]), ("↑", "2d".to_string()));
    assert_eq!(trend_streak(&dd, &[12.0, 11.0, 10.0]).0, "↓");
    assert_eq!(trend_streak(&dd, &[10.0, 10.0, 10.0]), ("→", "0s".to_string()));
    assert_eq!(trend_streak(&dd[..1], &[10.0]), ("→", "0s".to_string()));
    assert_eq!(trend_streak(&dd[..2], &[10.0, 11.0]), ("↑", "1d".to_string())); // two closes ARE a run
    // the direction is read off the LAST two closes, whatever sits mid-series
    let d5: Vec<NaiveDate> = (1..=5).map(|d| NaiveDate::from_ymd_opt(2024, 1, d).unwrap()).collect();
    assert_eq!(trend_streak(&d5, &[1.0, 2.0, 5.0, 3.0, 4.0]), ("↑", "1d".to_string()));

    // money formatting (Python {:,.2f})
    assert_eq!(fmt_money2(1234567.5), "1,234,567.50");
    assert_eq!(fmt_money2(12.3), "12.30");

    // PT inflation parse: BPstat index is a JSON ARRAY (the bug was only handling objects)
    let pt = serde_json::json!({
        "dimension": {"reference_date": {"category": {"index": ["2024-11-30", "2024-12-31", "2025-01-31"]}}},
        "value": [2.1, 2.4, 2.6]
    });
    let s = parse_pt_series(&pt);
    assert_eq!(s.get(&2024), Some(&2.4)); // last month of 2024 wins
    assert_eq!(s.get(&2025), Some(&2.6));
    // object-form index (sorted by position) still works
    let pt_obj = serde_json::json!({
        "dimension": {"reference_date": {"category": {"index": {"2024-12-31": 1, "2024-11-30": 0}}}},
        "value": [2.1, 2.4]
    });
    assert_eq!(parse_pt_series(&pt_obj).get(&2024), Some(&2.4));
    assert!(parse_pt_series(&Value::Null).is_empty());
    // an index with no `value` array, and an index that is neither array nor object, parse to nothing
    let no_value = serde_json::json!({"dimension": {"reference_date": {"category": {"index": ["2024-12-31"]}}}});
    assert!(parse_pt_series(&no_value).is_empty());
    let scalar = serde_json::json!({"dimension": {"reference_date": {"category": {"index": 5}}}, "value": [2.4]});
    assert!(parse_pt_series(&scalar).is_empty());

    // (r17) Eurostat HICP parse: sparse {position: rate} value keyed off the time index; last
    // month of a year wins; junk -> empty. One parser serves the COICOP-2018 successor and the
    // frozen pre-2026 archive.
    let eu = serde_json::json!({
        "dimension": {"time": {"category": {"index": {"2025-11": 0, "2025-12": 1, "2026-06": 2}}}},
        "value": {"0": 2.4, "1": 2.3, "2": 2.9}
    });
    let s = parse_eurostat_hicp(&eu);
    assert_eq!(s.get(&2025), Some(&2.3)); // December wins the year
    assert_eq!(s.get(&2026), Some(&2.9)); // partial year = newest month YoY
    let eu_hole = serde_json::json!({
        "dimension": {"time": {"category": {"index": {"2025-12": 0, "2026-01": 1}}}},
        "value": {"0": 2.3}
    });
    assert_eq!(parse_eurostat_hicp(&eu_hole).get(&2026), None); // sparse hole skipped, not zeroed
    assert!(parse_eurostat_hicp(&Value::Null).is_empty());

    // (r18) staleness tripwire: frozen-not-empty feed self-reports from March of the next
    // year; healthy feed silent; Jan/Feb grace (prior-year max still legitimate); empty
    // stays None (the ERROR path owns empty).
    let day = |y, m, d| chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap();
    let frozen: BTreeMap<i32, f64> = [(2024, 2.4), (2025, 2.3)].into();
    let healthy: BTreeMap<i32, f64> = [(2025, 2.3), (2026, 2.9)].into();
    assert_eq!(infl_series_stale(&frozen, day(2026, 7, 19)), Some(2025)); // r17 blindness caught
    assert_eq!(infl_series_stale(&healthy, day(2026, 7, 19)), None);
    assert_eq!(infl_series_stale(&frozen, day(2026, 2, 28)), None); // early-year grace
    assert_eq!(infl_series_stale(&frozen, day(2026, 3, 1)), Some(2025)); // grace ends in March
    assert_eq!(infl_series_stale(&BTreeMap::new(), day(2026, 7, 19)), None);
    }

    /// `ca_premium_range` renders the permanence ladder for the footer. All three arms, because the
    /// slice patterns are the whole function: a one-band series must print the flat form, not a
    /// `lo→hi` range against itself, and a laddered one must show FIRST→LAST rather than any
    /// interior band.
    #[test]
    fn ca_premium_range_covers_its_three_arms() {
        assert_eq!(ca_premium_range(&[]), "—");
        assert_eq!(ca_premium_range(&[(1, 2.0)]), "+2.00%");
        assert_eq!(ca_premium_range(&[(1, 0.5), (3, 1.0), (5, 2.5)]), "+0.50→+2.50%");
    }

    /// (#327) The three legs of the proxy match, one refusal each. The MAGNITUDE leg is the reason this
    /// is not just `corr_tail >= 0.99`: a 2x tracker of the same index correlates ~1.00 by construction
    /// and compounds to a different number entirely, and (#319) already let a "Bull 2" ETP reach rank 5
    /// off a shape-only judgement. The noisy-twin case is the admit: two wrappers on one benchmark
    /// differ by tracking error and fees, never by nothing, so a test that only accepts identity would
    /// pass here and refuse every real pair.
    #[test]
    fn proxy_corr_needs_shape_and_magnitude_and_overlap() {
        // the pattern DRIFTS on purpose: a near-zero-sum one compounds a 2x twin to the same place and
        // the magnitude leg would pass vacuously (it did, on the first draft of this test).
        let own: Vec<f64> = (0..30usize).map(|i| if i.is_multiple_of(3) { 4.0 } else { -1.0 }).collect();
        // same series -> admitted, and the correlation is exactly 1
        assert_eq!(proxy_corr(&own, &own), Some(1.0));
        // a 2x twin: perfectly correlated, wildly different compounding -> REFUSED on magnitude
        let two_x: Vec<f64> = own.iter().map(|r| r * 2.0).collect();
        assert!(corr_tail(&own, &two_x).unwrap() > 0.999, "the 2x twin must still correlate ~1");
        assert_eq!(proxy_corr(&own, &two_x), None);
        // an inverse twin: correlation -1 -> refused on shape before magnitude is consulted
        assert_eq!(proxy_corr(&own, &own.iter().map(|r| -r).collect::<Vec<_>>()), None);
        // 23 months of overlap -> refused on evidence, whatever the numbers say
        assert_eq!(proxy_corr(&own[..23], &own[..23]), None);
        assert!(proxy_corr(&own[..24], &own[..24]).is_some());
        // a real same-index twin: tracking error on every month, same destination -> ADMITTED
        let noisy: Vec<f64> = own.iter().enumerate().map(|(i, r)| r + if i % 2 == 0 { 0.03 } else { -0.03 }).collect();
        assert!(proxy_corr(&own, &noisy).is_some(), "a noisy same-index twin must pass");
    }

    /// (#327) The fee charge lands on BORROWED bars only. Own bars byte-identical is the whole point:
    /// a fund's real record must not move because something older was glued under it.
    #[test]
    fn charge_ter_lowers_only_the_borrowed_years() {
        let dates: Vec<NaiveDate> = (0..4).map(|i| NaiveDate::from_ymd_opt(2016 + i, 1, 1).unwrap()).collect();
        let own_first = dates[2]; // 2018: bars 0 and 1 are borrowed, 2 and 3 are the listing's own
        let mut closes = vec![100.0, 100.0, 100.0, 100.0];
        charge_ter_gap(&dates, &mut closes, own_first, 1.0);
        assert_eq!(&closes[2..], &[100.0, 100.0], "the listing's own bars must not move");
        // 2 years back at +1%/yr -> the older bar is raised most, so growth INTO the listing reads lower
        assert!((closes[0] - 100.0 * 1.01f64.powf(2.0)).abs() < 0.05, "{}", closes[0]);
        assert!(closes[0] > closes[1] && closes[1] > 100.0);
        // a cheaper young listing (negative gap) genuinely would have kept more -> borrowed bars fall
        let mut cheaper = vec![100.0; 4];
        charge_ter_gap(&dates, &mut cheaper, own_first, -1.0);
        assert!(cheaper[0] < 100.0 && cheaper[3] == 100.0);
        // no gap -> no touch at all
        let mut flat = vec![100.0; 4];
        charge_ter_gap(&dates, &mut flat, own_first, 0.0);
        assert_eq!(flat, vec![100.0; 4]);
    }

    /// (#889) The gap is OWN minus DONOR, and either fee missing means no charge at all. Quarter and half
    /// are exact in f64, so the differences compare with assert_eq.
    #[test]
    fn ter_gap_is_own_minus_donor_and_needs_both_fees() {
        assert_eq!(ter_gap(Some(0.5), Some(0.25)), Some(0.25), "dearer listing -> positive gap");
        assert_eq!(ter_gap(Some(0.25), Some(0.5)), Some(-0.25), "cheaper listing -> negative gap, signed on purpose");
        assert_eq!(ter_gap(Some(0.5), Some(0.5)), Some(0.0));
        assert_eq!(ter_gap(None, Some(0.25)), None, "own fee unknown");
        assert_eq!(ter_gap(Some(0.5), None), None, "donor fee unknown");
        assert_eq!(ter_gap(None, None), None);
    }

    /// (#529) THE LOOK-AHEAD INVARIANT, every field at once. `census_344_..` proves one field (`tr_cagr`)
    /// stops at the cutoff; every other field `backtest_quote` writes was trusted on its own receipt. This
    /// hands it the same record with the future cut off and demands the identical Quote, compared as JSON
    /// so a field added later that peeks past `as_of` reds here without anyone having to name it. Both the
    /// empty windows map the backtest ships and a ci-shaped one, since the anchor average is a ±days window.
    #[test]
    fn look_ahead_backtest_quote_ignores_the_future() {
        let dates: Vec<NaiveDate> = (0..120i32).map(|m| NaiveDate::from_ymd_opt(2010 + m / 12, (m % 12) as u32 + 1, 15).unwrap()).collect();
        let closes: Vec<f64> = (0..120).map(|m| 100.0 * 1.01f64.powi(m) * (1.0 + 0.15 * (m as f64 / 5.0).sin())).collect();
        let divs: Vec<(NaiveDate, f64)> = (0..10).map(|y| (NaiveDate::from_ymd_opt(2010 + y, 6, 15).unwrap(), 1.0 + y as f64)).collect();
        let ci: BTreeMap<String, i64> = [("1Y".to_string(), 182), ("1M".to_string(), 15)].into();
        for windows in [BTreeMap::new(), ci] {
            for as_of in [40, 59, 65, 83, 100] {
                let seen: Vec<_> = divs.iter().copied().filter(|(d, _)| *d <= dates[as_of]).collect();
                let full = backtest_quote("X", &dates, &closes, &divs, as_of, 12, &windows);
                let cut = backtest_quote("X", &dates[..=as_of], &closes[..=as_of], &seen, as_of, 12, &windows);
                assert_eq!(serde_json::to_string(&full).unwrap(), serde_json::to_string(&cut).unwrap(), "as_of {as_of}, {windows:?}");
            }
        }
    }

    /// (#529) The same invariant for the fundamental join: rows filed after the cutoff must change no
    /// factor. Two planted traps, because both are how a filing leaks: a restatement of FY2014 filed in
    /// 2019 with wild numbers (its `period_end` is old, its `filed` is not), and the rows of later years.
    /// Every field is populated so every factor has something to read.
    #[test]
    fn look_ahead_fund_factors_ignores_the_future() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        let row = |y: i32, filed: NaiveDate, k: f64| FundRow {
            filed,
            financial: false,
            cash_ttm: None,
            period_end: ymd(y, 12, 31),
            revenue: Some(1000.0 * k),
            gross_margin: Some(40.0 + k),
            op_margin: Some(20.0 + k),
            net_margin: Some(10.0 + k),
            pretax_margin: Some(12.0 + k),
            eps: Some(2.0 * k),
            shares: Some(100.0 - k),
            prior_eps: Some(1.8 * k),
            prior_shares: Some(101.0 - k),
            roe: Some(15.0 + k),
            roa: Some(8.0 + k),
            assets: Some(5000.0 * k),
            roic: Some(12.0 + k),
            fcf_margin: Some(9.0 + k),
            interest_cover: Some(8.0 + k),
            net_cash_rev: Some(k - 10.0),
            ebitda: Some(300.0 * k),
            net_debt: Some(200.0 * k),
            debt: Some(250.0 * k),
            rnd_margin: Some(5.0 + k),
            payout_margin: Some(4.0 + k),
            rec_margin: Some(10.0 + k),
            sga_margin: Some(15.0 - k),
            sbc_margin: Some(1.0 + k / 10.0),
            ocf_margin: Some(18.0 + k),
            gw_assets: Some(10.0 + k),
            soft_assets: Some(20.0 + k),
            dep_rate: Some(5.0 + k / 10.0),
            lev: Some(2.0 + k / 10.0),
            currency: Some("USD".into()),
            ffo_margin: Some(14.0 + k),
            sti: Some(50.0 * k),
            strict: None,
            full_from: None,
            eps_filed: None,
            shares_filed: None,
        };
        let mut rows: Vec<FundRow> = (2010..=2021).map(|y| row(y, ymd(y + 1, 2, 15), 1.0 + 0.1 * (y - 2010) as f64)).collect();
        rows.push(row(2014, ymd(2019, 8, 1), 50.0));
        for cutoff in [ymd(2013, 3, 1), ymd(2016, 6, 1), ymd(2019, 7, 31), ymd(2020, 3, 1), ymd(2021, 12, 31)] {
            let seen: Vec<FundRow> = rows.iter().filter(|r| r.filed <= cutoff).cloned().collect();
            assert!(seen.len() < rows.len(), "the trap is live at {cutoff}");
            for yrs in [1, 5] {
                let full = serde_json::to_string(&fund_factors(&rows, cutoff, yrs)).unwrap();
                assert_eq!(full, serde_json::to_string(&fund_factors(&seen, cutoff, yrs)).unwrap(), "{cutoff} {yrs}y");
            }
        }
    }

    /// (#673) A filer's first XBRL 10-K carries the year before as a comparative, so FY2009 and FY2008 can
    /// share one filing date. `max_by_key` keeps the LAST maximum, which made the answer whichever of the
    /// two came later in the slice; the newest `period_end` must win in either order.
    #[test]
    fn fund_as_of_filed_tie_takes_newest_period_in_any_order() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        let fy = |y: i32| FundRow { filed: ymd(2010, 2, 26), period_end: ymd(y, 12, 31), ..Default::default() };
        for rows in [[fy(2009), fy(2008)], [fy(2008), fy(2009)]] {
            assert_eq!(fund_as_of(&rows, ymd(2010, 3, 1)).map(|r| r.period_end), Some(ymd(2009, 12, 31)));
        }
    }

    /// (#676) Growth compares whole FISCAL years: the older row is found by `period_end` (within 45 days of
    /// `now.period_end - k*365`), not by stepping the cutoff back by filing date. Planted as GOOG and NCLH
    /// read. GOOG files in the first week of February and drifts a few days a year, so a 5-year filing-date
    /// step landed on a 6-year span and a 1-year step skipped a year. NCLH's newest 10-K was a year old at
    /// the cutoff, so the year-ago row WAS the as-of row and revenue growth read 0.
    #[test]
    fn fund_factors_compare_whole_fiscal_years() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        let near = |got: Option<f64>, want: f64| assert!((got.unwrap() - want).abs() < 1e-9, "{got:?} vs {want}");
        let fy = |end: NaiveDate, filed: NaiveDate, rev: f64| FundRow { period_end: end, filed, revenue: Some(rev), ..Default::default() };
        let mut goog = [
            fy(ymd(2017, 12, 31), ymd(2018, 2, 6), 5.0),
            fy(ymd(2018, 12, 31), ymd(2019, 2, 5), 10.0),
            fy(ymd(2019, 12, 31), ymd(2020, 2, 4), 20.0),
            fy(ymd(2020, 12, 31), ymd(2021, 2, 3), 40.0),
            fy(ymd(2021, 12, 31), ymd(2022, 2, 2), 80.0),
            fy(ymd(2022, 12, 31), ymd(2023, 2, 3), 240.0),
            fy(ymd(2023, 12, 31), ymd(2024, 1, 31), 320.0),
        ];
        // 5y back from FY2023 is FY2018 (10), not FY2017 (5: the filing-date step read 129.7%); 1y back is
        // FY2022 (240), not FY2021 (80: it read 300%). One field on k = yrs, one on k = 1, so a `k * 365`
        // that drifts is caught on the far step AND the near one.
        let f = fund_factors(&goog, ymd(2024, 2, 1), 5);
        near(f.rev_cagr, 100.0);
        near(f.rev_yoy, (320.0 / 240.0 - 1.0) * 100.0);
        near(f.rev_accel, (320.0 / 240.0 - 1.0) * 100.0 - 100.0);
        // `rnd_growth` reaches three fiscal years back the same way: FY2020 (40), where a cutoff 3y back saw FY2019
        goog[3].rnd_margin = Some(10.0);
        goog[6].rnd_margin = Some(5.0);
        near(fund_factors(&goog, ymd(2024, 2, 1), 5).rnd_growth, (5.0 * 320.0 / 100.0 - 10.0 * 40.0 / 100.0) / 40.0 * 100.0);
        // NCLH: FY2022 filed 2023-02-28 is the as-of row at 2024-02-28 and cutoff - 365 days is that very
        // day, so the filing-date step handed back `now` itself; FY2021 is the year before it
        let nclh = [fy(ymd(2021, 12, 31), ymd(2022, 2, 25), 100.0), fy(ymd(2022, 12, 31), ymd(2023, 2, 28), 150.0)];
        let f = fund_factors(&nclh, ymd(2024, 2, 28), 1);
        near(f.rev_yoy, 50.0);
        near(f.rev_cagr, 50.0);
        // the window is 45 days either side of the target, edges inclusive: 2022-11-16 and 2023-02-14 are in,
        // 2022-11-15 and 2023-02-15 are out (the only other row is `now`, a whole year off the target)
        let now = fy(ymd(2023, 12, 31), ymd(2024, 2, 1), 200.0);
        for (off, hit) in [(-46, false), (-45, true), (45, true), (46, false)] {
            let rows = [now.clone(), fy(ymd(2022, 12, 31) + Duration::days(off), ymd(2023, 3, 1), 100.0)];
            let got = fund_factors(&rows, ymd(2024, 3, 1), 5).rev_yoy;
            assert_eq!(got.is_some(), hit, "{off} days off the target");
            if hit {
                near(got, 100.0);
            }
        }
        // `filed <= cutoff` comes first and its edge is inclusive: a first XBRL 10-K carries the year before,
        // filed the same day, and both are seen at that cutoff; a restatement of that year filed the day after
        // is not
        let (fy22, fy21) = (fy(ymd(2022, 12, 31), ymd(2023, 2, 10), 150.0), fy(ymd(2021, 12, 31), ymd(2023, 2, 10), 100.0));
        let restated = fy(ymd(2021, 12, 31), ymd(2023, 2, 11), 1000.0);
        near(fund_factors(&[fy22.clone(), fy21.clone()], ymd(2023, 2, 10), 1).rev_yoy, 50.0);
        near(fund_factors(&[fy22, fy21, restated], ymd(2023, 2, 10), 1).rev_yoy, 50.0);
        // inside the window the LATEST filing wins, even over a row nearer the target: a restated year
        let restated = fy(ymd(2022, 12, 15), ymd(2023, 6, 1), 50.0);
        let rows = [now.clone(), fy(ymd(2022, 12, 31), ymd(2023, 2, 1), 100.0), restated];
        near(fund_factors(&rows, ymd(2024, 3, 1), 5).rev_yoy, 300.0);
        // two rows filed the same day: the newest `period_end` wins, in either slice order
        let (a, b) = (fy(ymd(2022, 12, 31), ymd(2023, 3, 1), 100.0), fy(ymd(2022, 12, 20), ymd(2023, 3, 1), 50.0));
        for rows in [[now.clone(), a.clone(), b.clone()], [now.clone(), b, a]] {
            near(fund_factors(&rows, ymd(2024, 3, 1), 5).rev_yoy, 100.0);
        }
        // `fcf_base` / `oe_base` take the median margin of `now` and the two fiscal years before it. Filings at
        // 2022-03-20, 2023-03-30 and 2024-02-10 left a cutoff 1y back only FY2021 and 2y back nothing, so the
        // filing-date step held two distinct rows and a median margin of 25, not 20
        let m = |end: NaiveDate, filed: NaiveDate, margin: f64| FundRow { fcf_margin: Some(margin), ..fy(end, filed, 200.0) };
        let rows = [m(ymd(2021, 12, 31), ymd(2022, 3, 20), 20.0), m(ymd(2022, 12, 31), ymd(2023, 3, 30), 10.0), m(ymd(2023, 12, 31), ymd(2024, 2, 10), 30.0)];
        let f = fund_factors(&rows, ymd(2024, 3, 1), 5);
        near(f.fcf_base, 20.0 * 200.0 / 100.0);
        near(f.oe_base, 20.0 * 200.0 / 100.0);
    }

    /// (#545) The TTM cash line rides the newest row but carries its own 10-Q filing date: a cutoff
    /// between the 10-K and that 10-Q sees the row and must not see the TTM.
    #[test]
    fn fund_factors_hides_a_cash_ttm_filed_after_the_cutoff() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        let cash = CashTtm { end: ymd(2026, 6, 30), filed: ymd(2026, 7, 23), ocf: 185.67, capex: 132.41, q_ocf: None, q_capex: None };
        let rows = [FundRow { filed: ymd(2026, 2, 4), period_end: ymd(2025, 12, 31), revenue: Some(400.0), cash_ttm: Some(cash.clone()), debt: Some(0.0), ..Default::default() }];
        assert_eq!(fund_factors(&rows, ymd(2026, 7, 22), 5).cash_ttm, None);
        assert_eq!(fund_factors(&rows, ymd(2026, 7, 23), 5).debt, Some(0.0), "(#703) a debt-free filer, not an unknown");
        assert_eq!(fund_factors(&rows, ymd(2026, 7, 23), 5).cash_ttm, Some(cash.clone()));
        assert_eq!(capex_ocf(&cash).round(), 71.0);
        assert_eq!(capex_ocf(&CashTtm { ocf: 0.0, ..cash.clone() }), f64::INFINITY, "no cash in: an infinite share");
        assert_eq!(capex_ocf(&CashTtm { ocf: 0.0, capex: 0.0, ..cash }), f64::INFINITY, "nothing in or out: still infinite, never 0/0");
    }

    /// (#784) `rows_at` serves a row's strict twin while its late line is unfiled at the cutoff, and the
    /// full row from that line's filing date on. A row with no late line reads as it is.
    #[test]
    fn rows_at_serves_the_twin_until_the_late_line_is_filed() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        let twin = FundRow { filed: ymd(2025, 2, 1), period_end: ymd(2024, 12, 31), revenue: Some(100.0), ..Default::default() };
        let full = FundRow { rnd_margin: Some(9.0), full_from: Some(ymd(2026, 2, 1)), ..twin.clone() };
        let full = FundRow { strict: Some(Box::new(twin)), ..full };
        let plain = FundRow { filed: ymd(2024, 2, 1), period_end: ymd(2023, 12, 31), rnd_margin: Some(7.0), ..Default::default() };
        let rows = [full, plain];
        let rnd = |cutoff| rows_at(&rows, cutoff).iter().map(|r| r.rnd_margin).collect::<Vec<_>>();
        assert_eq!(rnd(ymd(2026, 1, 31)), [None, Some(7.0)], "the day before: the twin");
        assert_eq!(rnd(ymd(2026, 2, 1)), [Some(9.0), Some(7.0)], "filed that day: the full row");
        assert_eq!(rnd(ymd(2027, 1, 1)), [Some(9.0), Some(7.0)]);
    }

    /// (#529) The two one-line as-of reads the walk also joins: insider trades and the FX rate. Each must
    /// read the same with everything after the cutoff deleted. (#789) The insider half deletes by TRADE
    /// date, so it cannot see the filing lag that [`InsiderTx`] documents.
    #[test]
    fn look_ahead_insider_and_fx_ignore_the_future() {
        let ymd = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        let txns: Vec<InsiderTx> = [(3, 1, true), (5, 20, false), (5, 31, true), (6, 1, true), (7, 1, false), (8, 9, true)]
            .map(|(m, d, buy)| InsiderTx { date: ymd(2020, m, d), buy })
            .into();
        let fx: BTreeMap<NaiveDate, f64> = [(ymd(2020, 1, 1), 1.1), (ymd(2020, 6, 1), 1.2), (ymd(2020, 9, 1), 1.3)].into();
        for c in [ymd(2020, 5, 31), ymd(2020, 6, 1), ymd(2020, 7, 15)] {
            let seen: Vec<InsiderTx> = txns.iter().copied().filter(|t| t.date <= c).collect();
            assert_eq!(insider_net_buys(&txns, c, 90), insider_net_buys(&seen, c, 90), "{c}");
            let fx_seen: BTreeMap<NaiveDate, f64> = fx.range(..=c).map(|(d, r)| (*d, *r)).collect();
            assert_eq!(rate_as_of(&fx, c), rate_as_of(&fx_seen, c), "{c}");
        }
    }

    /// A zero close is skipped as a splice endpoint: it neither reads as a joint itself (0/x, x/0) nor hides
    /// a real joint that follows it.
    #[test]
    fn splice_trim_start_skips_a_zero_close_without_losing_a_later_joint() {
        let wk: Vec<NaiveDate> = (0..4).map(|i| NaiveDate::from_ymd_opt(2024, 6, 3).unwrap() + Duration::days(7 * i)).collect();
        assert_eq!(splice_trim_start(&wk, &[10.0, 0.0, 10.0, 11.0], 2.0), 0, "a zero bar is not a joint");
        assert_eq!(splice_trim_start(&wk, &[10.0, 0.0, 10.0, 100.0], 2.0), 3, "the joint after the zero bar still trims");
    }

    /// (#833) Off (`min` 0) and under the floor keep the full window; at or past the floor a short history
    /// averages over all its closes, and a full one still uses `n`.
    #[test]
    fn stretch_window_widens_only_past_the_floor() {
        assert_eq!(stretch_window(500, 1000, 0), 1000, "off");
        assert_eq!(stretch_window(200, 1000, 252), 1000, "under the floor");
        assert_eq!(stretch_window(252, 1000, 252), 252, "at the floor");
        assert_eq!(stretch_window(500, 1000, 252), 500);
        assert_eq!(stretch_window(1500, 1000, 252), 1000, "a full history keeps n");
        assert!((above_long_ma_pct(&[5.0, 5.0, 10.0], stretch_window(3, 4, 2)) - 50.0).abs() < 1e-9);
    }

    /// (#833) A session count converts at the cadence (daily is the identity, 2y is 24 monthly bars) and 0 stays 0.
    #[test]
    fn per_cadence_scales_without_a_floor() {
        assert_eq!(per_cadence(504, 252), 504);
        assert_eq!(per_cadence(504, 12), 24);
        assert_eq!(per_cadence(0, 12), 0);
    }

    /// (#1034) A coin's daily chart counts 365 bars a year, so its 200-week window is 1448 bars; a stock,
    /// a dashed share class and a fund keep 252 and the 1000-session window.
    #[test]
    fn a_coin_counts_365_daily_bars_a_year() {
        assert_eq!(daily_bars_per_year("BTC-EUR"), 365);
        assert_eq!(daily_bars_per_year("ETH-USD"), 365);
        assert_eq!(daily_bars_per_year("AAPL"), 252);
        assert_eq!(daily_bars_per_year("BRK-B"), 252);
        assert_eq!(daily_bars_per_year("VWCE.DE"), 252);
        let n = crate::config::LONG_MA_SESSIONS;
        assert_eq!(per_cadence(n, daily_bars_per_year("BTC-EUR")), 1448);
        assert_eq!(per_cadence(n, daily_bars_per_year("AAPL")), 1000);
    }

    /// An average at or below zero reads 0 from both stretch gauges instead of a ratio over it; the two
    /// controls pin the arithmetic (average 8, last 6 or 10 -> 25%).
    #[test]
    fn long_ma_gauges_read_zero_when_the_average_is_not_positive() {
        assert_eq!(below_long_ma_pct(&[0.0, 0.0], 2), 0.0);
        assert_eq!(above_long_ma_pct(&[0.0, 0.0], 2), 0.0);
        assert_eq!(below_long_ma_pct(&[-2.0, -1.0], 2), 0.0, "an average of -1.5 would otherwise read +33%");
        assert_eq!(above_long_ma_pct(&[-1.0, -2.0], 2), 0.0, "an average of -1.5 would otherwise read +33%");
        assert!((below_long_ma_pct(&[10.0, 6.0], 2) - 25.0).abs() < 1e-9);
        assert!((above_long_ma_pct(&[6.0, 10.0], 2) - 25.0).abs() < 1e-9);
    }

    /// (#372) `pond_rows` sends a Wikipedia URL to the table parser and any other URL to the CSV one, so a
    /// page read under the wrong host yields nothing rather than garbage rows.
    #[test]
    fn pond_rows_picks_its_parser_from_the_url_host() {
        let wiki = "<table id=\"constituents\"><tr><th>Symbol</th><th>Security</th><th>GICS Sector</th></tr>\n\
                    <tr><td><a>BRK.B</a></td><td><a>Berkshire</a></td><td>Financials</td></tr></table>";
        let csv = "Symbol,Security,GICS Sector\nBRK.B,Berkshire,Financials\nMMM,3M,Industrials";
        let page = "https://en.wikipedia.org/wiki/List_of_S%26P_400_companies";
        assert_eq!(pond_rows(page, wiki, &[]), vec![("BRK-B".to_string(), "Financials".to_string())]);
        assert!(pond_rows(page, csv, &[]).is_empty(), "a CSV body has no constituents table");
        assert_eq!(
            pond_rows("https://example.com/sp.csv", csv, &[]),
            vec![("BRK-B".to_string(), "Financials".to_string()), ("MMM".to_string(), "Industrials".to_string())]
        );
        assert!(pond_rows("https://example.com/sp.csv", wiki, &[]).is_empty(), "a table body has no CSV rows");
    }

    /// A factor-tilt fund that also carries another narrow token (an ESG overlay) is not claimed by the
    /// factor sleeve; the same fund without the overlay is, and only while the sleeve is on.
    #[test]
    fn factor_sleeve_tier_refuses_a_factor_fund_that_carries_another_narrow_token() {
        assert_eq!(factor_sleeve_tier("xtrackers msci world quality ucits etf 1c", "quality", true), Some(FACTOR_TIER));
        assert_eq!(factor_sleeve_tier("xtrackers msci world quality esg ucits etf 1c", "quality", true), None);
        assert_eq!(factor_sleeve_tier("xtrackers msci world quality ucits etf 1c", "quality", false), None);
    }

    /// Years that print no EPS at all (and no comparatives) leave the brief at the revenue chain.
    #[test]
    fn annual_brief_stops_at_the_revenue_chain_when_no_year_reports_eps() {
        let y = |year: i32, revenue: f64| AnnualReport {
            year, revenue, gross_margin: None, op_margin: None, net_margin: None, eps: None, shares: Some(10.0),
            prior_eps: None, prior_shares: None, quarters: 1,
        };
        assert_eq!(annual_brief(&[y(2023, 600.0), y(2022, 500.0)]).as_deref(), Some("rev 2y 500\u{2192}600 (+20%/yr)"));
    }

    /// A span of zero or less reads `0s` (no unit fits), while the smallest unit still prints.
    #[test]
    fn fmt_duration_reads_a_zero_or_negative_span_as_zero_seconds() {
        assert_eq!(fmt_duration(Duration::seconds(0)), "0s");
        assert_eq!(fmt_duration(Duration::seconds(-90)), "0s");
        assert_eq!(fmt_duration(Duration::seconds(59)), "59s");
    }

    /// An hourly series answers None when it is too short for the lookback or when the base bar is 0.
    #[test]
    fn intraday_pct_declines_a_zero_base_and_a_short_series() {
        assert_eq!(intraday_pct(&[0.0, 5.0], 1), None);
        assert_eq!(intraday_pct(&[5.0], 1), None);
        assert_eq!(intraday_pct(&[4.0, 5.0], 1), Some(25.0));
    }

    /// (2026-12-20) The feed's "no value" sentinel is dropped, not carried as a rate. BPstat's PT CPI
    /// series opens 1949-12-31 with -100.0 (no 1948 month to compare against); a year-over-year rate off
    /// a non-negative index cannot fall below -100, so -100.0 is the sentinel. Keeping it failed
    /// `inflation_pt_parses` on the (-20, 50) plausibility band and would print 1949 as -100% inflation.
    #[test]
    fn parse_pt_series_drops_the_no_value_sentinel() {
        let pt = serde_json::json!({
            "dimension": {"reference_date": {"category": {"index": ["1949-12-31", "1950-12-31", "1951-12-31"]}}},
            "value": [-100.0, 0.9, 11.0]
        });
        assert_eq!(parse_pt_series(&pt), BTreeMap::from([(1950, 0.9), (1951, 11.0)]));
        // a value below the floor is dropped too, and a NaN never reaches the map
        let bad = serde_json::json!({
            "dimension": {"reference_date": {"category": {"index": ["2024-12-31", "2025-12-31"]}}},
            "value": [-150.0, null]
        });
        assert!(parse_pt_series(&bad).is_empty());
    }

    /// A BPstat date shorter than a year is skipped, not sliced: only the full date lands in the map.
    /// (#943) So is one whose fourth byte falls inside a multi-byte char, which panicked the slice.
    #[test]
    fn parse_pt_series_skips_a_date_too_short_to_carry_a_year() {
        let pt = serde_json::json!({
            "dimension": {"reference_date": {"category": {"index": ["202", "201é-01", "2024-12-31"]}}},
            "value": [9.9, 8.8, 2.4]
        });
        assert_eq!(parse_pt_series(&pt), BTreeMap::from([(2024, 2.4)]));
    }

    /// (#559) A committee whose name reduces to nothing (here the bare word PAC, no connected org) is never
    /// listed, so its gifts have no firm to count for; a named sibling still counts.
    #[test]
    fn pac_cycle_breadth_skips_a_committee_whose_name_reduces_to_nothing() {
        let cm_row = |id: &str, name: &str, org: &str| format!("{id}|{name}|||||||||||C|{org}|");
        let cm = [cm_row("C1", "PAC", ""), cm_row("C2", "ACME PAC", "ACME CORP")].join("\n");
        let mut f = [""; 22];
        (f[0], f[5], f[14], f[16]) = ("C1", "24K", "100", "H1");
        let nameless_gift = f.join("|");
        f[0] = "C2";
        let acme_gift = f.join("|");
        let b = pac_cycle_breadth(&cm, &format!("{nameless_gift}\n{acme_gift}"));
        assert_eq!(b.len(), 1, "{b:?}");
        assert_eq!(b.get("ACME"), Some(&("ACME CORP".to_string(), 1)));
    }
}

#[test]
fn serie_e_hurdle() {
    // (#315) the buy lane's hurdle: E's 3.5% cap + its 1.00 top band, compounded over the whole window
    assert_eq!(serie_e_best_pct(), 4.5);
    assert!((serie_e_multiple(8.0) - 1.422101).abs() < 1e-6, "{}", serie_e_multiple(8.0));
    assert!((serie_e_multiple(20.0) - 2.411714).abs() < 1e-6, "{}", serie_e_multiple(20.0));
    let h = serie_e_multiple(8.0);
    // strictly beats: the window AT the hurdle is not a win, one under it never counts
    assert_eq!(beats_serie_e(&[h, h + 1e-9, h + 1.0, h + 2.0, 1.0], 8.0), 3);
}

/// (#388) `switch_edge` against a Python replay of the same two legs. A big gain on a small TER cut
/// loses; a small gain on a big cut wins; a loss position forfeits its shield; zero gain at the SAME
/// TER is exactly nothing, which is what keeps a held fund from being told to switch into itself.
#[test]
fn switch_edge_prices_the_tax_paid_early() {
    let close = |a: f64, b: f64| (a - b).abs() < 1e-6;
    let e = switch_edge(10000.0, 3000.0, 0.20, 0.12, 0.28, 0.07, 20);
    assert!(close(e, -1278.6977140548115), "{e}");
    let e = switch_edge(10000.0, 500.0, 0.20, 0.06, 0.28, 0.07, 20);
    assert!(close(e, 427.54883860674454), "{e}");
    let e = switch_edge(10000.0, -2000.0, 0.20, 0.12, 0.28, 0.07, 20);
    assert!(close(e, -155.0516287026694), "{e}");
    let e = switch_edge(10000.0, 0.0, 0.20, 0.07, 0.28, 0.07, 20);
    assert!(close(e, 660.9815153910313), "{e}");
    assert_eq!(switch_edge(10000.0, 0.0, 0.20, 0.20, 0.28, 0.07, 20), 0.0);
}

/// (#1226) A Cboe daily history keys US-order dates by day number; the header, a 0 close and a bad row drop out.
#[test]
fn cboe_history_keys_us_dates_by_day_number() {
    let d = |y, m, dd| NaiveDate::from_ymd_opt(y, m, dd).unwrap().num_days_from_ce();
    let csv = "DATE,BXM\n03/22/2002,1003.04\n03/25/2002, 0 \nbad\n12/31/2002 , 912.5 \n";
    assert_eq!(parse_cboe_daily(&Value::String(csv.into())), BTreeMap::from([(d(2002, 3, 22), 1003.04), (d(2002, 12, 31), 912.5)]));
    assert!(parse_cboe_daily(&Value::Null).is_empty());
}

/// (#486) The Bonds table's arithmetic against a Python replay. A flat yield earns its coupon and
/// nothing else (6% a year compounds monthly to +6.17%); a rise from 5% to 6% costs ~7.3% of price
/// for 0.42% of coupon; a 0% yield takes the no-discount branch; a missing month ends the chain.
#[test]
fn bond_index_rebuilds_a_10y_return_from_yields() {
    let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
    let csv = Value::String("observation_date,GS10\n1953-04-01,2.83\n1953-05-01,.\nbad\n1953-06-01, 3.11 \n".into());
    assert_eq!(parse_fred_monthly(&csv), BTreeMap::from([(1953 * 12 + 3, 2.83), (1953 * 12 + 5, 3.11)]));
    assert!(parse_fred_monthly(&Value::Null).is_empty());
    let shiller = "Date,SP500,Dividend,Earnings\n1871-01-01,4.44,0.26,0.4\n1871-02-01,4.5,,0.4\n1871-03-01,4.61,0,0.4\n1871-04-01,0,0.26,0.4\n1871-05-01, 5.2 ,0.26,\n";
    assert_eq!(parse_shiller_yield(&Value::String(shiller.into())), BTreeMap::from([(1871 * 12, 0.26 / 4.44), (1871 * 12 + 4, 0.26 / 5.2)]));
    let long = "Date,SP500,Dividend,Earnings,Consumer Price Index,Long Interest Rate\n1871-01-01,4.44,0.26,0.4,12.46,5.32\n1871-02-01,4.5,0.26,0.4,12.84,\n1871-03-01,4.61,0.26,0.4,13.03,0\n1871-04-01,4.74,0.26,0.4,12.56, 5.33 \n2023-10-01,4269.4,,,,\n";
    assert_eq!(parse_shiller_long(&Value::String(long.into())), BTreeMap::from([(1871 * 12, 5.32), (1871 * 12 + 3, 5.33)]));
    // (#1238) April reads March's price under January's E, July June's under April's; a 0 or blank side drops
    let ep = "Date,SP500,Dividend,Earnings\n1871-01-01,4.0,0.26,0.4\n1871-02-01,5.0,0.26,0.5\n1871-03-01,8.0,0.26,0\n1871-04-01,0,0.26,0.6\n1871-05-01,10.0,0.26,0.7\n1871-06-01, 15.0 ,0.26,\nbad\n";
    assert_eq!(parse_shiller_ep(&Value::String(ep.into())), BTreeMap::from([(1871 * 12 + 3, 100.0 * 0.4 / 8.0), (1871 * 12 + 6, 100.0 * 0.6 / 15.0)]));

    assert!(close(bond_month_return(6.0, 6.0), 0.005));
    assert!(close(bond_month_return(5.0, 6.0), -0.06898120137880402), "{}", bond_month_return(5.0, 6.0));
    assert!(close(bond_month_return(1.0, 0.0), 0.1), "{}", bond_month_return(1.0, 0.0));
    assert!(bond_month_return(-0.5, -0.6) > 0.0, "a negative yield falling further still gains");

    let flat: BTreeMap<i32, f64> = (0..=24).map(|m| (24000 + m, 6.0)).collect();
    let index = bond_index(&flat);
    assert_eq!(index[&24000], 1.0);
    assert!(close(bond_cum(&index, 1).unwrap(), 6.167781186449828), "{:?}", bond_cum(&index, 1));
    assert!(close(bond_cum(&index, 2).unwrap(), (1.005f64.powi(24) - 1.0) * 100.0));
    assert_eq!(bond_cum(&index, 3), None, "24 months cannot answer 3 years");
    assert_eq!(bond_cum(&BTreeMap::new(), 1), None);

    let mut gap = flat.clone();
    gap.remove(&24005);
    let index = bond_index(&gap);
    assert_eq!(index.keys().next(), Some(&24006), "the chain restarts after the hole");
    assert_eq!(bond_cum(&index, 2), None, "so 2Y reads n/a, never a splice");
    assert!(close(bond_cum(&index, 1).unwrap(), 6.167781186449828));
}

/// (#1477) The two payout checks. D1: a second row 7 days after the first with the same amount, or within 1 %,
/// is flagged; 8 days apart or 2 % off is not. D2: a payout over a quarter of the close before it is flagged even
/// alone; one under it is not; a 100x slip either way is flagged against the median of 5 or more, and not against
/// 4; 55x and 145x flag, 45x and 155x do not; a special dividend 12x the regular one and a monthly payer are left
/// alone; a payout with no close before it gets no D2 check. (#1493) A payout of exactly a quarter is not over it; a
/// payout reads the close before its ex-date, never the ex-date's own, and a zero close is no close; an even count's
/// median is the mean of its two middle ratios, so a slip 100x under (0.4 + 1.6) / 2 and one 60x under a median the
/// low tail does not drag are flagged.
#[test]
fn payout_flags_catch_duplicates_and_unit_slips() {
    let day = |n: i64| NaiveDate::from_ymd_opt(2020, 1, 1).unwrap() + Duration::days(n);
    let dates: Vec<NaiveDate> = (0..60).map(|k| day(30 * k)).collect();
    let closes = vec![100.0; 60];
    let q = |k: i64, a: f64| (day(90 * k + 15), a);
    let flagged = |divs: &[(NaiveDate, f64)]| -> Vec<(usize, u8)> {
        payout_flags(&dates, &closes, divs).into_iter().enumerate().filter(|(_, f)| *f != 0).collect()
    };
    let payer = |a: f64, slip: Option<f64>| -> Vec<(NaiveDate, f64)> { (0..8).map(|k| q(k, if k == 5 { slip.unwrap_or(a) } else { a })).collect() };
    let clean = payer(0.5, None);
    assert_eq!(flagged(&clean), vec![], "a clean quarterly payer");
    let with = |days: i64, amount: f64| {
        let mut v = clean.clone();
        v.insert(4, (clean[3].0 + Duration::days(days), amount));
        v
    };
    assert_eq!(flagged(&with(7, 0.5)), vec![(4, 1)], "the same payout again 7 days later");
    assert_eq!(flagged(&with(7, 0.505)), vec![(4, 1)], "within 1 %");
    assert_eq!(flagged(&with(8, 0.5)), vec![], "8 days apart is two payouts");
    assert_eq!(flagged(&with(7, 0.51)), vec![], "2 % apart is two payouts");
    assert_eq!(flagged(&[q(0, 26.0)]), vec![(0, 2)], "over a quarter of the close, alone");
    assert_eq!(flagged(&[q(0, 24.0)]), vec![], "under it, alone: no median to read against");
    assert_eq!(flagged(&payer(0.5, Some(0.005))), vec![(5, 2)], "100x too small");
    assert_eq!(flagged(&payer(0.1, Some(10.0))), vec![(5, 2)], "100x too big, under the quarter");
    assert_eq!(flagged(&payer(0.1, Some(5.5))), vec![(5, 2)], "55x");
    assert_eq!(flagged(&payer(0.1, Some(14.5))), vec![(5, 2)], "145x");
    assert_eq!(flagged(&payer(0.1, Some(4.5))), vec![], "45x");
    assert_eq!(flagged(&payer(0.1, Some(15.5))), vec![], "155x");
    assert_eq!(flagged(&payer(0.5, Some(6.0))), vec![], "a special dividend 12x the regular one");
    let four: Vec<_> = [0.5, 0.5, 0.5, 0.005].iter().enumerate().map(|(k, a)| q(k as i64, *a)).collect();
    assert_eq!(flagged(&four), vec![], "4 payouts carry no median");
    let five: Vec<_> = [0.5, 0.5, 0.5, 0.5, 0.005].iter().enumerate().map(|(k, a)| q(k as i64, *a)).collect();
    assert_eq!(flagged(&five), vec![(4, 2)], "5 do");
    let monthly: Vec<_> = (0..12).map(|k| (day(30 * k + 5), 0.4)).collect();
    assert_eq!(flagged(&monthly), vec![], "a monthly payer");
    assert_eq!(flagged(&[(day(-10), 1000.0)]), vec![], "no close before it, no D2 check");
    assert_eq!(flagged(&[q(0, 25.0)]), vec![], "exactly a quarter is not over it");
    assert_eq!(payout_flags(&dates[..2], &[100.0, 1.0], &[(dates[1], 0.5)]), vec![0], "read against the close before its ex-date, never the ex-date's own");
    assert_eq!(payout_flags(&dates[..1], &[0.0], &[q(0, 0.5)]), vec![0], "a zero close is no close");
    let even = |amounts: &[f64]| -> Vec<(usize, u8)> { flagged(&amounts.iter().enumerate().map(|(k, a)| q(k as i64, *a)).collect::<Vec<_>>()) };
    assert_eq!(even(&[0.4, 0.4, 1.6, 1.6, 1.6, 0.01]), vec![(5, 2)], "an even count's median is the mean of its two middle ratios: 100x under (0.4 + 1.6) / 2");
    assert_eq!(even(&[0.6, 0.6, 0.6, 0.6, 0.02, 0.01]), vec![(5, 2)], "60x under a median the low tail does not drag");
}

/// (#1477) The guard keeps payouts up to the last bar and drops what is flagged on that same history, so a
/// cutoff never reads a later payout: five early payouts at 0.01 that the full history (six more at 1.00) reads
/// as 100x slips are clean on the early slice. The census question reads only the last 365 days.
#[test]
fn guard_payouts_reads_only_the_cutoffs_own_history() {
    let day = |n: i64| NaiveDate::from_ymd_opt(2020, 1, 1).unwrap() + Duration::days(n);
    let dates: Vec<NaiveDate> = (0..60).map(|k| day(30 * k)).collect();
    let closes = vec![100.0; 60];
    let q = |k: i64, a: f64| (day(90 * k + 15), a);
    let divs: Vec<_> = (0..11).map(|k| q(k, if k < 5 { 0.01 } else { 1.0 })).collect();
    let early = guard_payouts(&dates[..=13], &closes[..=13], &divs);
    assert_eq!(early, divs[..5].to_vec(), "on its own slice the early payer is clean, and nothing past day 390 is read");
    assert_eq!(guard_payouts(&dates, &closes, &divs), divs[5..].to_vec(), "the whole history drops the five");
    assert_eq!(guard_payouts(&[], &[], &divs), vec![]);
    let mut dup: Vec<_> = (0..7).map(|k| q(k, 0.5)).collect();
    dup.insert(4, (dup[3].0 + Duration::days(3), 0.5));
    let at = &dates[..=20];
    assert_eq!(guard_payouts(at, &closes[..=20], &dup).len(), 7, "the duplicate goes, the seven stay");
    assert!(payout_guard_moves_1y(at, &closes[..=20], &dup), "a flagged payout 308 days before the cutoff");
    let mut early_dup: Vec<_> = (0..7).map(|k| q(k, 0.5)).collect();
    early_dup.insert(1, (day(22), 0.5));
    assert!(!payout_guard_moves_1y(at, &closes[..=20], &early_dup), "flagged, but 578 days back");
    assert!(!payout_guard_moves_1y(at, &closes[..=20], &(0..7).map(|k| q(k, 0.5)).collect::<Vec<_>>()), "nothing flagged");
    assert!(!payout_guard_moves_1y(&[], &[], &dup));
    let edge = |d: i64| vec![(day(d - 5), 0.5), (day(d), 0.5)];
    assert!(!payout_guard_moves_1y(at, &closes[..=20], &edge(235)), "exactly 365 days back is outside the year");
    assert!(payout_guard_moves_1y(at, &closes[..=20], &edge(236)), "364 days back is inside it");
}

/// (#1488) The cadence-honest anchor. On monthly bars the shipped legs read 1D as the last month's move, 1W as 0 %
/// (its window holds only the endpoint) and 1M with the endpoint averaged into its own anchor; with the switch on,
/// 1D and 1W read None and 1M reads off the bar before the endpoint, while 1Y does not move. On daily bars under the
/// page's map every leg reads the same either way; under the default map the endpoint leaves its own 1W anchor; and a
/// 1D leg across a seven-day gap reads None only with the switch on. (#1493) A zero half reads the day's last bar, not
/// the mean of the day's bars, in the strict anchor and in the shipped one alike.
#[test]
fn anchor_strict_respects_bar_cadence() {
    let leg = |v: &[Option<(String, f64)>], label: &str| HORIZONS.iter().position(|(l, _)| *l == label).and_then(|i| v[i].as_ref().map(|(_, p)| *p));
    let none = BTreeMap::new();
    let months: Vec<NaiveDate> = (0..36).map(|k| NaiveDate::from_ymd_opt(2020 + k / 12, (k % 12) as u32 + 1, 1).unwrap()).collect();
    let mc: Vec<f64> = (0..36).map(|k| 100.0 * 1.01f64.powi(k)).collect();
    let off = horizon_changes_with(&months, &mc, None, &none, None, false);
    let on = horizon_changes_with(&months, &mc, None, &none, None, true);
    assert!((leg(&off, "1D").unwrap() - 1.0).abs() < 1e-9, "shipped: a month's move under the 1D label");
    assert_eq!(leg(&off, "1W"), Some(0.0), "shipped: the 1W anchor is the endpoint itself");
    let blended = (mc[35] / ((mc[34] + mc[35]) / 2.0) - 1.0) * 100.0;
    assert!((leg(&off, "1M").unwrap() - blended).abs() < 1e-9, "shipped: the endpoint averaged into its own 1M anchor");
    assert_eq!((leg(&on, "1D"), leg(&on, "1W")), (None, None), "monthly bars cannot measure a day or a week");
    assert!((leg(&on, "1M").unwrap() - 1.0).abs() < 1e-9, "1M off the bar before the endpoint: {:?}", leg(&on, "1M"));
    assert_eq!(leg(&on, "1Y"), leg(&off, "1Y"), "a window far from the endpoint reads the same");
    let days: Vec<NaiveDate> = (0..400).map(|k| NaiveDate::from_ymd_opt(2020, 1, 1).unwrap() + Duration::days(k)).collect();
    let dc: Vec<f64> = (0..400i32).map(|k| 100.0 * 1.001f64.powi(k) * (1.0 + 0.01 * (f64::from(k % 7) - 3.0))).collect();
    let page: BTreeMap<String, i64> = [("1W", 3), ("1M", 15), ("6M", 91), ("1Y", 182)].into_iter().map(|(l, h)| (l.to_string(), h)).collect();
    assert_eq!(horizon_changes_with(&days, &dc, None, &page, None, true), horizon_changes_with(&days, &dc, None, &page, None, false), "daily, page map");
    let (w_off, w_on) = (horizon_changes_with(&days, &dc, None, &none, None, false), horizon_changes_with(&days, &dc, None, &none, None, true));
    assert_ne!(leg(&w_on, "1W"), leg(&w_off, "1W"), "the default 1W window reaches the endpoint; on, it leaves it out");
    assert_eq!(leg(&w_on, "1Y"), leg(&w_off, "1Y"));
    let mut gap: Vec<NaiveDate> = days[..300].to_vec();
    gap.push(days[299] + Duration::days(7));
    let gc = &dc[..301];
    assert!(leg(&horizon_changes_with(&gap, gc, None, &page, None, false), "1D").is_some());
    assert_eq!(leg(&horizon_changes_with(&gap, gc, None, &page, None, true), "1D"), None, "six days from its target");
    assert_eq!(anchor_strict(&days[..1], &dc[..1], days[0], 7), None, "one bar is all endpoint");
    let (twice, tc) = ([days[0], days[1], days[1], days[2]], [1.0, 2.0, 4.0, 8.0]);
    assert_eq!(anchor_strict(&twice, &tc, days[1], 0), Some(4.0), "a zero half reads the day's last bar, not its mean");
    let zero: BTreeMap<String, i64> = [("1D".to_string(), 0)].into_iter().collect();
    assert_eq!(leg(&horizon_changes_with(&twice, &tc, None, &zero, None, false), "1D"), Some(100.0), "and so does the shipped anchor");
}


/// (#1502) The census's two views as plain functions: the walk's reads the monthly chart's last bar and checks its bars
/// against the daily chart, the merged one reads the series' last bar, and a chart with no bar has no view. These are
/// the lines (#1493) found out of the suite's reach under `print_parity`.
#[test]
fn parity_views_read_the_last_bar() {
    let day = |y: i32, m: u32, d: u32| NaiveDate::from_ymd_opt(y, m, d).unwrap();
    let md: Vec<NaiveDate> = (1..=12).map(|m| day(2025, m, 1)).collect();
    let mc: Vec<f64> = (1..=12).map(|m| 100.0 + f64::from(m)).collect();
    let dd: Vec<NaiveDate> = (0..300).map(|k| day(2025, 1, 1) + Duration::days(k)).collect();
    let dcl: Vec<f64> = (0..300).map(|k| 100.0 + f64::from(k)).collect();
    let (walk, bars) = parity_walk_view("W", &md, &mc, &[], &dd, &dcl).expect("a chart with bars has a view");
    assert_eq!(walk.price_eur, Some(112.0), "the last monthly close");
    assert_eq!(bars, bar_check(&md, &mc, &dd, &dcl));
    assert!(bars.checked > 0, "the daily chart covers its months: {bars:?}");
    assert!(parity_walk_view("W", &[], &[], &[], &dd, &dcl).is_none(), "no monthly bar, no view");
    let merged = parity_merged_view("W", &dd, &dcl, &[]).expect("a series with bars has a view");
    assert_eq!(merged.price_eur, Some(399.0), "the last daily close");
    assert!(parity_merged_view("W", &[], &[], &[]).is_none());
}

/// (#1512) The walk's bars: the month Yahoo serves twice keeps one bar, the live close under the month's first day;
/// the daily chart then closes that month and any month after it, so a chart cached before a month end gets the
/// month's true last close and the new month its own bar, and no month before the chart's last one is touched. One
/// bar in the last month lands on the 1st too. A chart that is not monthly at its tail, or too short to tell, comes
/// back as served.
#[test]
fn walk_bars_keep_one_fresh_bar_for_the_last_month() {
    let day = |y: i32, m: u32, d: u32| NaiveDate::from_ymd_opt(y, m, d).unwrap();
    let months: Vec<NaiveDate> = (1..=10).map(|m| day(2025, m, 1)).collect();
    let mc: Vec<f64> = (1..=10).map(|m| 100.0 + f64::from(m)).collect();
    // the first `keep` months of 2025, then `tail`
    let with = |keep: usize, tail: &[(NaiveDate, f64)]| -> (Vec<NaiveDate>, Vec<f64>) {
        (months[..keep].iter().copied().chain(tail.iter().map(|t| t.0)).collect(), mc[..keep].iter().copied().chain(tail.iter().map(|t| t.1)).collect())
    };
    // as served on 11 November: the month in progress twice, its own bar and the live one
    let (served, sc) = with(10, &[(day(2025, 11, 1), 120.0), (day(2025, 11, 11), 121.0)]);
    assert_eq!(walk_bars(&served, &sc, &[], &[]), with(10, &[(day(2025, 11, 1), 121.0)]), "one November bar: the live close under the 1st");
    // the page's daily chart closes October at 110.7 and November at 123
    let dd = [day(2025, 10, 27), day(2025, 10, 30), day(2025, 10, 31), day(2025, 11, 3), day(2025, 11, 12)];
    let dc = [108.5, 110.5, 110.7, 122.0, 123.0];
    assert_eq!(walk_bars(&served, &sc, &dd, &dc), with(10, &[(day(2025, 11, 1), 123.0)]), "November closes on the daily chart; October keeps its own 110");
    // a chart cached on 28 October and read on 12 November
    let (cached, cc) = with(9, &[(day(2025, 10, 1), 108.0), (day(2025, 10, 28), 109.0)]);
    assert_eq!(walk_bars(&cached, &cc, &dd, &dc), with(9, &[(day(2025, 10, 1), 110.7), (day(2025, 11, 1), 123.0)]), "October's true last close, and November's own bar");
    // the same cache after a 2 for 1 split it has not seen: the daily chart is on the new share, so the tail stays
    let halved: Vec<f64> = dc.iter().map(|c| c / 2.0).collect();
    assert_eq!(walk_bars(&cached, &cc, &dd, &halved), with(9, &[(day(2025, 10, 1), 109.0)]), "two shares are never joined");
    assert_eq!(walk_bars(&cached, &cc, &dd[1..], &dc[1..]), with(9, &[(day(2025, 10, 1), 109.0)]), "no daily bar by the chart's last day: nothing to compare");
    // the daily bar of the chart's own last day is the one compared: 121.5 against the live 121, not the 60 before it
    let own_day = [day(2025, 11, 10), day(2025, 11, 11), day(2025, 11, 12)];
    assert_eq!(walk_bars(&served, &sc, &own_day, &[60.0, 121.5, 123.0]), with(10, &[(day(2025, 11, 1), 123.0)]));
    assert_eq!(walk_bars(&served, &sc, &own_day, &[121.5, 60.0, 123.0]), with(10, &[(day(2025, 11, 1), 121.0)]), "and a day off the band is not");
    // the band's edges, 0.67 to 1.5 of the daily close: 150 against 100 is out, 149 in; 67 in, 66.8 and 66 out
    let edge = |live: f64| walk_bars(&[day(2025, 9, 1), day(2025, 10, 1), day(2025, 10, 28)], &[90.0, 95.0, live], &[day(2025, 10, 28), day(2025, 10, 31)], &[100.0, 101.0]).1[1];
    assert_eq!((edge(150.0), edge(149.0), edge(67.0), edge(66.8), edge(66.0)), (150.0, 101.0, 101.0, 66.8, 66.0));
    // one bar in the last month: already on the 1st, or the live bar alone
    let (single, sgc) = with(10, &[(day(2025, 11, 1), 120.0)]);
    assert_eq!(walk_bars(&single, &sgc, &[], &[]), (single.clone(), sgc.clone()));
    let (live, lvc) = with(10, &[(day(2025, 11, 11), 121.0)]);
    assert_eq!(walk_bars(&live, &lvc, &[], &[]), with(10, &[(day(2025, 11, 1), 121.0)]), "a live bar alone moves to its month's first day");
    assert_eq!(walk_bars(&single, &sgc, &dd[..3], &dc[..3]), (single.clone(), sgc.clone()), "a daily chart that ends a month earlier changes nothing");
    // not monthly at the tail, or too short to tell: as served
    let daily = [day(2025, 11, 5), day(2025, 11, 6), day(2025, 11, 7), day(2025, 11, 10), day(2025, 11, 11)];
    let flat = [1.0, 2.0, 3.0, 4.0, 5.0];
    assert_eq!(walk_bars(&daily, &flat, &dd, &dc), (daily.to_vec(), flat.to_vec()), "a daily tail");
    let weekly = [day(2025, 10, 20), day(2025, 10, 27), day(2025, 11, 3)];
    assert_eq!(walk_bars(&weekly, &flat[..3], &dd, &dc), (weekly.to_vec(), flat[..3].to_vec()), "a weekly step into a new month");
    let nineteen = [day(2025, 10, 1), day(2025, 10, 13), day(2025, 11, 1), day(2025, 11, 11)];
    assert_eq!(walk_bars(&nineteen, &flat[..4], &[], &[]), (nineteen.to_vec(), flat[..4].to_vec()), "19 days is not a month's step");
    let twenty = [day(2025, 10, 1), day(2025, 10, 12), day(2025, 11, 1), day(2025, 11, 11)];
    assert_eq!(walk_bars(&twenty, &flat[..4], &[], &[]), (twenty[..3].to_vec(), vec![1.0, 2.0, 4.0]), "20 days is");
    assert_eq!(walk_bars(&served[10..], &sc[10..], &dd, &dc), (served[10..].to_vec(), sc[10..].to_vec()), "two bars of one month and nothing before them");
    assert_eq!(walk_bars(&live[9..], &lvc[9..], &[], &[]), (single[9..].to_vec(), lvc[9..].to_vec()), "two bars a month apart are a monthly tail");
    assert_eq!(walk_bars(&months[..1], &mc[..1], &dd, &dc), (months[..1].to_vec(), mc[..1].to_vec()), "one bar");
    assert_eq!(walk_bars(&[], &[], &dd, &dc), (Vec::new(), Vec::new()));
    assert_eq!(walk_bars(&served, &sc[..11], &[], &[]), (single.clone(), sgc.clone()), "a close short: the bars that have one");
}

/// (#1512) The walk's view reads the month Yahoo serves twice as a cutoff reads a month: its legs are those of the
/// chart with one bar for that month on the 1st, not those of the chart as served.
#[test]
fn parity_walk_view_reads_the_last_month_once() {
    let leg = |v: &[Option<(String, f64)>], label: &str| HORIZONS.iter().position(|(l, _)| *l == label).and_then(|i| v[i].as_ref().map(|(_, p)| *p));
    let months: Vec<NaiveDate> = (0..30).map(|k| NaiveDate::from_ymd_opt(2023 + (5 + k) / 12, ((5 + k) % 12) as u32 + 1, 1).unwrap()).collect();
    let mc: Vec<f64> = (0..30).map(|k| 100.0 * 1.02f64.powi(k)).collect();
    let live = mc[29] * 1.05;
    let (mut served, mut sc) = (months.clone(), mc.clone());
    served.push(NaiveDate::from_ymd_opt(2025, 11, 11).unwrap());
    sc.push(live);
    let mut once = mc.clone();
    once[29] = live;
    let view = |d: &[NaiveDate], c: &[f64]| backtest_quote("W", d, c, &[], c.len() - 1, 12, &BTreeMap::new());
    let (walk, _) = parity_walk_view("W", &served, &sc, &[], &[], &[]).expect("a chart with bars has a view");
    assert_eq!(months[29], NaiveDate::from_ymd_opt(2025, 11, 1).unwrap(), "the chart's own November bar");
    assert_eq!(walk.price_eur, Some(live), "the live close");
    assert_eq!(walk.perf, view(&months, &once).perf, "the legs of one November bar on the 1st");
    assert!(leg(&walk.perf, "1Y").is_some());
    assert_ne!(leg(&walk.perf, "1Y"), leg(&view(&served, &sc).perf, "1Y"), "not the legs of the chart as served");
}

/// (#1509) Each switch serves only its own group from the walk's view, a missing leg included: 1Y brings 6M, the long
/// average brings both its reads, `perf_nominal` is written only when the page scores on it, and all three off change
/// nothing.
#[test]
fn serve_walk_moves_only_its_switched_group() {
    let day = |k: i64| NaiveDate::from_ymd_opt(2025, 1, 1).unwrap() + Duration::days(k);
    let (dd, dcl): (Vec<NaiveDate>, Vec<f64>) = (0..300).map(|k| (day(k), 100.0 + k as f64)).unzip();
    let mut page = parity_merged_view("P", &dd, &dcl, &[]).expect("a series with bars has a view");
    let at = |l: &str| HORIZONS.iter().position(|(h, _)| *h == l).unwrap();
    page.perf = (0..HORIZONS.len()).map(|i| Some((format!("p{i}"), i as f64))).collect();
    (page.below_ma_pct, page.above_ma_pct) = (1.0, 2.0);
    let mut walk = page.clone();
    walk.perf = (0..HORIZONS.len()).map(|i| Some((format!("w{i}"), 1000.0 + i as f64))).collect();
    walk.perf[at("5Y")] = None; // a leg the walk's chart is too short for
    (walk.below_ma_pct, walk.above_ma_pct) = (7.0, 9.0);
    let served = |on: [bool; 3], nominal: bool| {
        let mut q = page.clone();
        if nominal {
            q.perf_nominal = q.perf.clone();
        }
        serve_walk(&mut q, &walk, on);
        q
    };
    let moved = |legs: &[Option<(String, f64)>]| -> Vec<&'static str> { HORIZONS.iter().enumerate().filter(|(i, _)| legs[*i] != page.perf[*i]).map(|(_, (l, _))| *l).collect() };
    let ma = |q: &Quote| (q.below_ma_pct, q.above_ma_pct);
    let off = served([false; 3], false);
    assert!(moved(&off.perf).is_empty() && off.perf_nominal.is_empty() && ma(&off) == (1.0, 2.0), "all off is the page's own");
    let y1 = served([true, false, false], false);
    assert_eq!(moved(&y1.perf), ["6M", "1Y"]);
    assert_eq!(y1.perf[at("1Y")], walk.perf[at("1Y")]);
    assert!(y1.perf_nominal.is_empty() && ma(&y1) == (1.0, 2.0), "no nominal legs made up, the average stays");
    let y5 = served([false, true, false], false);
    assert_eq!((moved(&y5.perf), &y5.perf[at("5Y")]), (vec!["5Y"], &None), "a leg the walk lacks is served missing");
    let avg = served([false, false, true], false);
    assert!(moved(&avg.perf).is_empty() && ma(&avg) == (7.0, 9.0), "both reads of the average, no leg");
    let nom = served([true, false, false], true);
    assert_eq!((moved(&nom.perf), moved(&nom.perf_nominal)), (vec!["6M", "1Y"], vec!["6M", "1Y"]), "the scored legs move too");
    assert_eq!(moved(&served([true; 3], false).perf), ["6M", "1Y", "5Y"]);
}

/// (#1484) Monthly bars against daily ones: a month whose bar closes on its last session reads 0; a bar 5 % off reads
/// one off, and is the worst; a month before the daily chart starts and the current (last) month are not checked.
/// (#1493) Nor is a month the daily chart starts inside, a month with no session or one with no monthly close; a
/// month whose one session is its first day is.
#[test]
fn bar_check_reads_each_month_against_its_last_session() {
    let day = |y: i32, m: u32, d: u32| NaiveDate::from_ymd_opt(y, m, d).unwrap();
    let ddates: Vec<NaiveDate> = (0..200).map(|k| day(2021, 1, 1) + Duration::days(k)).collect();
    let dcloses: Vec<f64> = (0..200).map(|k| 100.0 + f64::from(k)).collect();
    let mdates: Vec<NaiveDate> = [(2020, 12), (2021, 1), (2021, 2), (2021, 3), (2021, 4), (2021, 5), (2021, 6), (2021, 7)].iter().map(|&(y, m)| day(y, m, 1)).collect();
    let mut mcloses: Vec<f64> = mdates.windows(2).map(|w| ddates.iter().rposition(|x| *x < w[1]).map_or(100.0, |i| dcloses[i])).collect();
    mcloses.push(dcloses[dcloses.len() - 1]);
    assert_eq!(mdates[0], day(2020, 12, 1), "the first month sits before the daily chart");
    let clean = bar_check(&mdates, &mcloses, &ddates, &dcloses);
    assert_eq!((clean.checked, clean.off, clean.worst, clean.worst_at), (6, 0, 0.0, None), "Jan-Jun checked, Dec 2020 and the current month not; no gap names no worst month");
    mcloses[3] *= 1.05;
    let slip = bar_check(&mdates, &mcloses, &ddates, &dcloses);
    assert_eq!((slip.checked, slip.off, slip.worst_at), (6, 1, Some(mdates[3])));
    assert!((slip.worst - 5.0).abs() < 1e-9, "{}", slip.worst);
    assert_eq!(bar_check(&mdates, &mcloses, &[], &[]), BarCheck::default(), "no daily chart, nothing checked");
    let kept = |keep: &dyn Fn(&NaiveDate) -> bool| {
        let (dd, dc): (Vec<NaiveDate>, Vec<f64>) = ddates.iter().zip(&dcloses).filter(|(d, _)| keep(d)).map(|(d, c)| (*d, *c)).unzip();
        bar_check(&mdates, &mcloses, &dd, &dc).checked
    };
    assert_eq!(kept(&|d: &NaiveDate| *d >= day(2021, 1, 15)), 5, "a month the daily chart starts inside is not checked");
    assert_eq!(kept(&|d: &NaiveDate| d.month() != 2 || d.day() == 1), 6, "a month whose one session is its first day is");
    assert_eq!(kept(&|d: &NaiveDate| d.month() != 3), 5, "a month with no session is not");
    mcloses[4] = 0.0;
    assert_eq!(bar_check(&mdates, &mcloses, &ddates, &dcloses).checked, 5, "nor a month with no monthly close");
}
