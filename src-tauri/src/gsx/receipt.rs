//! GSX's receipts, cut down on arrival to what SkyNexus shows: what it is
//! for, the operator and the total. A receipt is an HTML document of up to
//! 1 MB (mostly the operator's logo and the styles), so it is read as text:
//! scripts, styles and tags are removed first. The total is the first cell
//! with a digit in the table row "Total", and when that is not a clear amount
//! nothing of the receipt goes out, as a wrong amount is worse than none. GSX
//! gives a receipt again, after a reconnect or when the pilot looks at it, so
//! each number counts once ([`Bills`], which the runner owns).

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::Instant;

use super::billing::{Builders, Told};
use super::block::icao;
use super::msg::clean;
use super::state::GsxState;

/// The most the EFB takes, and of each of its texts.
const MAX: usize = 8;
pub(super) const MAX_KIND: usize = 16;
pub(super) const MAX_OPERATOR: usize = 24;
const MAX_CURRENCY: usize = 3;
const MAX_MILLI: u64 = 10_000_000_000;
/// A receipt's own time is taken when it is this close to now.
const NEAR_MS: i64 = 24 * 3_600_000;
/// Receipts kept to know one by.
const MAX_SEEN: usize = 64;
const MAX_NUMBER: usize = 64;
/// A document over this is not read.
const MAX_HTML: usize = 8 * 1024 * 1024;

/// What a message of GSX has for a receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Receipt {
    Read(Box<Read>),
    /// Not understood; what to know it by.
    Unread(String),
}

/// A receipt that is understood.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    pub number: Option<String>,
    pub kind: String,
    pub operator: String,
    pub currency: String,
    /// The total, in thousandths.
    pub milli: u64,
}

/// A receipt on the frames.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GsxBill {
    /// Epoch ms: the time in its number, else when it was first seen.
    pub at: u64,
    pub apt: String,
    /// What it is for, in GSX's words ("CATERING").
    pub k: String,
    pub op: String,
    pub cur: String,
    pub amt: f64,
}

/// The payload of `/receipt`; None when there is no receipt in it.
pub fn parse(v: &Value) -> Option<Receipt> {
    let html = v.get("html")?.as_str().filter(|h| !h.trim().is_empty())?;
    let doc = if html.len() > MAX_HTML {
        Doc::default()
    } else {
        Doc::of(html)
    };
    let number = number(&doc);
    let unread = || {
        let mut h = DefaultHasher::new();
        html.hash(&mut h);
        Receipt::Unread(number.clone().unwrap_or_else(|| format!("{:x}", h.finish())))
    };
    Some(read(v, &doc, number.clone()).map_or_else(unread, |r| Receipt::Read(Box::new(r))))
}

fn read(v: &Value, doc: &Doc, number: Option<String>) -> Option<Read> {
    let operator = clean(v.get("operator")?.as_str()?, MAX_OPERATOR)?;
    let (currency, milli) = total(doc)?;
    let kind = kind(&doc.title).unwrap_or_else(|| "Service".into());
    Some(Read {
        number,
        kind,
        operator,
        currency,
        milli,
    })
}

/// Where a `<span>` begins or ends in the text of a cell: one text may go on
/// over it, or another begin.
const SOFT: char = '\u{1}';
/// Where anything else does that ends a text.
const HARD: char = '\u{2}';

/// Where a tag begins or ends over which the text goes on.
const JOIN: char = '\u{3}';

/// The texts of a document, without the tags between them: of table cells,
/// and of what else ends a line.
#[derive(Debug, Default)]
struct Doc {
    title: String,
    cells: Vec<String>,
    /// The cells of each table row.
    rows: Vec<Vec<usize>>,
}

/// Where `what` (lower case) begins in `s`, whatever its case.
fn find(s: &str, what: &str) -> Option<usize> {
    let (s, what) = (s.as_bytes(), what.as_bytes());
    s.windows(what.len()).position(|w| w.eq_ignore_ascii_case(what))
}

/// Up to and with the `>` that ends this tag, which may be in quotes before.
fn tag_end(s: &str) -> usize {
    let mut quote = None;
    for (i, b) in s.bytes().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return i + 1,
            None => {}
        }
    }
    s.len()
}

/// Reads a document into a [`Doc`].
#[derive(Default)]
struct Reader {
    doc: Doc,
    /// The text of the cell so far.
    text: String,
    /// The row that is open.
    row: Option<Vec<usize>>,
    in_cell: bool,
    in_title: bool,
    /// How many `<svg>` deep. What is in one is no text, its title neither.
    svg: usize,
}

impl Reader {
    fn text(&mut self, t: &str) {
        if self.svg > 0 {
            return;
        }
        let to = if self.in_title {
            &mut self.doc.title
        } else {
            &mut self.text
        };
        to.extend(decode(t).chars().filter(|c| c.is_whitespace() || !c.is_control()));
    }

    /// The cell's text is over.
    fn cell(&mut self) {
        let text = std::mem::take(&mut self.text);
        if parts(&text).next().is_some() {
            if let Some(row) = &mut self.row {
                row.push(self.doc.cells.len());
            }
            self.doc.cells.push(text);
        }
    }

    /// The row is over, if there was one.
    fn row(&mut self) {
        self.cell();
        self.in_cell = false;
        self.doc.rows.extend(self.row.take());
    }

    fn tag(&mut self, name: &str, close: bool, empty: bool) {
        if name == "svg" {
            let more = usize::from(!close && !empty);
            self.svg = self.svg.saturating_sub(usize::from(close)) + more;
        }
        if self.svg > 0 {
            return;
        }
        match name {
            "title" => self.in_title = !close && self.doc.title.is_empty(),
            // These go on with the text. Not `sup`: it can be the cents.
            "a" | "abbr" | "b" | "bdi" | "bdo" | "big" | "code" | "data" | "em" | "font" | "i" | "label" | "mark"
            | "nobr" | "small" | "strong" | "time" | "tt" | "u" | "var" | "wbr" => self.text.push(JOIN),
            "span" => self.text.push(SOFT),
            // Struck out: a number next to it is not to be read for sure.
            "s" | "del" | "strike" => self.text.push(char::REPLACEMENT_CHARACTER),
            "td" | "th" => {
                self.cell();
                self.in_cell = !close && self.row.is_some();
            }
            "tr" => {
                self.row();
                self.row = (!close).then(Vec::new);
            }
            "table" | "thead" | "tbody" | "tfoot" => self.row(),
            _ if self.in_cell => self.text.push(HARD),
            _ => self.cell(),
        }
    }
}

impl Doc {
    fn of(html: &str) -> Doc {
        let mut r = Reader::default();
        let mut rest = html;
        while !rest.is_empty() {
            let at = rest.find('<').unwrap_or(rest.len());
            let (text, from) = rest.split_at(at);
            r.text(text);
            if from.is_empty() {
                break;
            }
            // A "<" that begins no tag is text.
            if !from[1..].starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?')) {
                r.text("<");
                rest = &from[1..];
                continue;
            }
            if from.starts_with("<!--") {
                rest = find(from, "-->").map_or("", |i| &from[i + 3..]);
                continue;
            }
            let (tag, after) = from.split_at(tag_end(from));
            rest = after;
            let inside = tag[1..].trim_end_matches('>');
            let close = inside.starts_with('/');
            let letters = inside.trim_start_matches('/').chars();
            let name: String = letters.take_while(char::is_ascii_alphanumeric).collect();
            match name.to_ascii_lowercase().as_str() {
                // Up to its end: what is in there is no text.
                skip @ ("script" | "style") if !close => {
                    let end = find(rest, &format!("</{skip}"));
                    rest = end.map_or("", |i| &rest[i..]);
                }
                "script" | "style" => {}
                name => r.tag(name, close, inside.ends_with('/')),
            }
        }
        r.row();
        r.doc
    }
}

fn single_spaced(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The texts in a cell.
fn parts(cell: &str) -> impl Iterator<Item = String> + '_ {
    let all = cell.split([SOFT, HARD]).map(|s| single_spaced(&s.replace(JOIN, "")));
    all.filter(|s| !s.is_empty())
}

/// Text with the entities that receipts can have in it replaced.
fn decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.bytes().take(10).position(|b| b == b';');
        match end.and_then(|i| entity(&rest[1..i]).map(|c| (c, i))) {
            Some((c, i)) => {
                out.push(c);
                rest = &rest[i + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out + rest
}

fn entity(name: &str) -> Option<char> {
    if let Some(n) = name.strip_prefix('#') {
        let n = match n.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16),
            None => n.parse(),
        };
        return char::from_u32(n.ok()?);
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "euro" => '€',
        "pound" => '£',
        "yen" => '¥',
        "cent" => '¢',
        _ => return None,
    })
}

/// What stands before RECEIPT or INVOICE in the title.
fn kind(title: &str) -> Option<String> {
    let is = |w: &str| {
        let w = w.trim_matches(|c: char| !c.is_alphanumeric());
        w.eq_ignore_ascii_case("receipt") || w.eq_ignore_ascii_case("invoice")
    };
    let words: Vec<&str> = title.split_whitespace().collect();
    let before = &words[..words.iter().position(|w| is(w))?];
    clean(&before.join(" "), MAX_KIND).filter(|k| k.contains(char::is_alphabetic))
}

/// What stands behind "Receipt #:", in the same text or the next.
fn number(doc: &Doc) -> Option<String> {
    let is = |s: &String| ["receipt #", "invoice #"].iter().any(|w| find(s, w) == Some(0));
    let mut texts = doc.cells.iter().flat_map(|c| parts(c)).skip_while(|s| !is(s));
    let label = texts.next()?;
    let same = label.split_once('#')?.1.trim_start_matches(':').trim().to_string();
    let n = Some(same).filter(|s| !s.is_empty()).or_else(|| texts.next())?;
    let ok = n.len() <= MAX_NUMBER && n.bytes().all(|b| b.is_ascii_graphic());
    ok.then_some(n)
}

/// The time and the airport in a number as GSX makes them
/// ("GSX-20260102T030405Z-XAAA"). The time is UTC, in epoch ms.
fn stamp(number: &str) -> Option<(Option<i64>, String)> {
    let (time, apt) = number.strip_prefix("GSX-")?.split_once('-')?;
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let (day, clock) = time.strip_suffix('Z')?.split_once('T')?;
    let form = day.len() == 8 && digits(day) && clock.len() == 6 && digits(clock);
    let letters = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit();
    let icao = apt.len() == 4 && apt.bytes().all(letters) && apt.starts_with(|c: char| c.is_ascii_uppercase());
    if !form || !icao {
        return None;
    }
    let at = NaiveDateTime::parse_from_str(time, "%Y%m%dT%H%M%SZ").ok();
    Some((at.map(|t| t.and_utc().timestamp_millis()), apt.to_string()))
}

/// The amount in the row of the total: its first cell with a digit. None when
/// that is no clear amount, with a minus before it, or when another row of
/// that name has another.
fn total(doc: &Doc) -> Option<(String, u64)> {
    let mut found: Option<(String, u64)> = None;
    for row in &doc.rows {
        let mut cells = row.iter().map(|i| doc.cells[*i].as_str());
        if !cells.any(is_total) {
            continue;
        }
        for c in cells {
            let digit = c.contains(char::is_numeric);
            let minus = c.contains([
                '-', '\u{2010}', '\u{2011}', '\u{2012}', '\u{2013}', '\u{2212}', '\u{fe63}', '\u{ff0d}',
            ]);
            if minus && !digit {
                return None;
            }
            if digit {
                let a = cell_amount(c)?;
                if found.as_ref().is_some_and(|f| *f != a) {
                    return None;
                }
                found = Some(a);
                break;
            }
        }
    }
    found
}

fn is_total(cell: &str) -> bool {
    let mut p = parts(cell);
    let one = p.next().filter(|_| p.next().is_none());
    one.is_some_and(|s| s.trim_end_matches(':').trim_end().eq_ignore_ascii_case("total"))
}

/// The amount of a cell: all of its text, or its first part when the next one
/// is what that is about in another currency. Else a part of a number could be
/// taken for all of it.
fn cell_amount(cell: &str) -> Option<(String, u64)> {
    if cut_number(cell) {
        return None;
    }
    let cell = &cell.replace(JOIN, "");
    let p: Vec<String> = parts(cell).collect();
    // Two spans with a space between them are two texts.
    let whole = p.len() == 1 || !(cell.contains(HARD) || spaced(cell));
    if whole {
        let all: String = cell.chars().filter(|c| !matches!(*c, SOFT | HARD)).collect();
        if let Some(a) = amount(&single_spaced(&all)) {
            return Some(a);
        }
    }
    let next = p.get(1)?.trim_matches(['~', '\u{2248}', '(', ')', ' ']);
    let (first, next) = (amount(&p[0])?, amount(next)?);
    let about = p[1].contains(['~', '\u{2248}']);
    (about || first.0 != next.0).then_some(first)
}

/// A digit, a tag and right behind it a digit: the second can be the cents, a
/// footnote or another number.
fn cut_number(cell: &str) -> bool {
    let (mut digit, mut tag) = (false, false);
    for c in cell.chars() {
        if matches!(c, SOFT | HARD | JOIN) {
            tag = true;
            continue;
        }
        if digit && tag && c.is_numeric() {
            return true;
        }
        (digit, tag) = (c.is_numeric(), false);
    }
    false
}

/// There is a space where a span begins or ends, between texts.
fn spaced(cell: &str) -> bool {
    let texts: Vec<&str> = cell
        .trim_matches(|c: char| c == SOFT || c.is_whitespace())
        .split(SOFT)
        .collect();
    let edge = |s: &str| s.starts_with(char::is_whitespace) || s.ends_with(char::is_whitespace);
    texts.len() > 1 && texts.iter().any(|s| edge(s))
}

/// "€47.25", "9.876,50 €", "USD 7": the currency and the thousandths.
fn amount(s: &str) -> Option<(String, u64)> {
    let digit = |c: char| c.is_ascii_digit();
    let (from, to) = (s.find(digit)?, s.rfind(digit)? + 1);
    let (before, after) = (s[..from].trim(), s[to..].trim());
    let cur = match (before, after) {
        (c, "") | ("", c) => c,
        _ => return None,
    };
    let currency = Some(cur).filter(|c| is_currency(c))?;
    let milli = thousandths(&s[from..to], three_decimals(currency))?;
    (milli <= MAX_MILLI).then(|| (currency.to_string(), milli))
}

/// The codes of ISO 4217: not any three capitals are a currency.
const CODES: &str = "AED AFN ALL AMD ANG AOA ARS AUD AWG AZN BAM BBD BDT BGN BHD BIF BMD BND BOB BRL BSD BTN BWP BYN \
    BZD CAD CDF CHF CLP CNY COP CRC CUP CVE CZK DJF DKK DOP DZD EGP ERN ETB EUR FJD FKP GBP GEL GHS GIP GMD GNF GTQ \
    GYD HKD HNL HTG HUF IDR ILS INR IQD IRR ISK JMD JOD JPY KES KHR KMF KPW KRW KWD KYD KZT LAK LBP LKR LRD LSL \
    LYD MAD MDL MGA MKD MMK MNT MOP MRU MUR MVR MWK MXN MYR MZN NAD NGN NIO NOK NPR NZD OMR PAB PEN PGK PHP PKR PLN \
    PYG QAR RON RSD RUB RWF SAR SBD SCR SDG SEK SGD SHP SLE SOS SRD SSP STN SVC SYP SZL THB TJS TMT TND TOP TRY TTD \
    TWD TZS UAH UGX USD UYU UZS VES VND VUV WST XAF XCD XCG XOF XPF YER ZAR ZMW ZWG";

pub(super) fn is_code(s: &str) -> bool {
    CODES.split(' ').any(|c| c == s)
}

/// A sign, a code, or one of the abbreviations in letters: not any word, as
/// "3 trucks" is no amount.
fn is_currency(s: &str) -> bool {
    const LETTERS: [&str; 14] = [
        "kr", "kr.", "Kr", "zł", "Kč", "Ft", "lei", "Fr", "Fr.", "R", "Rs", "RM", "Rp", "S/.",
    ];
    let sign = |c: char| matches!(c, '$' | '£' | '¥' | '₣' | '\u{20A0}'..='\u{20CF}' | '฿' | '﷼');
    let code = is_code(s);
    let signed = s.contains(sign) && s.chars().all(|c| sign(c) || c.is_alphabetic());
    let short = s.encode_utf16().count() <= MAX_CURRENCY;
    short && (code || signed || LETTERS.contains(&s))
}

/// Currencies of which "1.234" is not 1234.
fn three_decimals(currency: &str) -> bool {
    matches!(currency, "BHD" | "IQD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND")
}

/// A number as any country writes it, in thousandths. The last separator is
/// the decimal one, unless there is only one kind of it and it makes groups.
fn thousandths(s: &str, three_decimals: bool) -> Option<u64> {
    let group = |c: char| matches!(c, '\'' | '’') || c.is_whitespace();
    if !s
        .chars()
        .all(|c| c.is_ascii_digit() || c == '.' || c == ',' || group(c))
    {
        return None;
    }
    let last = s.rfind(['.', ',']);
    let (whole, part) = match last {
        None => (s, ""),
        Some(i) => {
            let (sep, part) = (s.as_bytes()[i] as char, &s[i + 1..]);
            let alone = s.matches(sep).count() == 1;
            let only = !s[..i].contains(|c: char| c != sep && !c.is_ascii_digit());
            // "1.234" and "1,234,567", but "0.500" and "9 876,507".
            let groups = !alone || (only && part.len() == 3 && !s.starts_with('0'));
            if groups && alone && three_decimals {
                return None;
            }
            if groups {
                (s, "")
            } else {
                (&s[..i], part)
            }
        }
    };
    if part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let parts: Vec<&str> = whole.split(|c: char| !c.is_ascii_digit()).collect();
    if parts.len() > 1 {
        // Of two or three digits (India), the last of three; one separator.
        let mut seps = whole.chars().filter(|c| !c.is_ascii_digit());
        let first = seps.next();
        let sizes = parts[1..].iter().all(|p| p.len() == 2 || p.len() == 3);
        let ends = parts.last().is_some_and(|p| p.len() == 3) && (1..=3).contains(&parts[0].len());
        if !sizes || !ends || !seps.all(|c| Some(c) == first) {
            return None;
        }
    }
    let whole: u64 = parts.concat().parse().ok()?;
    let part: u64 = format!("{part:0<3}").parse().ok()?;
    whole.checked_mul(1_000)?.checked_add(part)
}

/// What became of a receipt.
#[derive(Debug, PartialEq, Eq)]
pub enum Added {
    New,
    /// It was there, or said to be nowhere, already.
    Same,
    /// GSX has no airport.
    Nowhere,
}

/// Puts a bill with the others: the newest last, at most eight.
pub(super) fn put(list: &mut Vec<GsxBill>, b: GsxBill) {
    list.push(b);
    list.sort_by_key(|b| b.at);
    if list.len() > MAX {
        list.remove(0);
    }
}

/// The bills that go out, the newest last: the receipts, one per number, and
/// those GSX is making that have no receipt.
#[derive(Debug, Default)]
pub struct Bills {
    list: Vec<GsxBill>,
    seen: VecDeque<String>,
    /// Those that did not go out and are in the log.
    told: VecDeque<String>,
    builders: Builders,
}

/// Keeps `key`; false when it was there.
fn remember(keys: &mut VecDeque<String>, key: String) -> bool {
    if keys.contains(&key) {
        return false;
    }
    keys.push_back(key);
    if keys.len() > MAX_SEEN {
        keys.pop_front();
    }
    true
}

impl Bills {
    /// `airport`: the one GSX has. What the receipt's own number says goes
    /// before: GSX can give a receipt of the airport the aircraft left, and
    /// gives one again to a Connector that restarted.
    pub fn add(&mut self, r: Read, airport: Option<&str>, epoch_ms: u64) -> Added {
        let (time, of) = r.number.as_deref().and_then(stamp).unzip();
        let near = |t: &i64| (epoch_ms as i64).abs_diff(*t) <= NEAR_MS as u64;
        let time = time.flatten().filter(near);
        let at = time.map_or(epoch_ms, |t| t as u64);
        let amt = r.milli as f64 / 1_000.0;
        let Some(apt) = of.or_else(|| airport.and_then(icao)) else {
            let key = r
                .number
                .unwrap_or_else(|| format!("{} {} {} {amt}", r.kind, r.operator, r.currency));
            return if remember(&mut self.told, key) {
                Added::Nowhere
            } else {
                Added::Same
            };
        };
        let what = || format!("{apt} {} {} {} {amt}", r.kind, r.operator, r.currency);
        let key = r.number.clone().unwrap_or_else(what);
        if !remember(&mut self.seen, key) {
            return Added::Same;
        }
        let time = time.map(|_| at);
        if let Some(i) = self.builders.receipt(&r.kind, &apt, time, epoch_ms, &self.list) {
            (self.list[i].amt, self.list[i].cur) = (amt, r.currency);
            return Added::New;
        }
        let bill = GsxBill {
            at,
            apt,
            k: r.kind,
            op: r.operator,
            cur: r.currency,
            amt,
        };
        put(&mut self.list, bill);
        Added::New
    }

    /// A receipt that is not understood; whether it is the first time.
    pub fn unread(&mut self, key: String) -> bool {
        remember(&mut self.told, key)
    }

    /// Takes the state of a GSX that runs, after every message: what it is
    /// making. The amounts that are new, for the log.
    pub fn observe(&mut self, st: &GsxState, now: Instant, epoch_ms: u64) -> Vec<Told> {
        self.builders.observe(&mut self.list, st, now, epoch_ms)
    }

    /// GSX stopped.
    pub fn stopped(&mut self, now: Instant) {
        self.builders.stopped(now);
    }

    /// The amounts to log now, with no message.
    pub fn due(&mut self, now: Instant) -> Vec<Told> {
        self.builders.due(now)
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.builders.deadline()
    }

    pub fn list(&self) -> &[GsxBill] {
        &self.list
    }

    /// MSFS is gone for good, or it is another account.
    pub fn reset(&mut self) {
        *self = Bills::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FUEL: &str = r#"<!DOCTYPE html>
<html><head><meta charset="utf-8">
<title>FUEL RECEIPT - Acme Fuels</title>
<style>.sum::after { content: "Total"; } /* <tr><td>Total</td><td>€1.00</td></tr> */</style>
</head><body>
<!-- <tr><td>Total</td><td>€2.00</td></tr> -->
<svg viewBox="0 0 1 1"><title>Total</title><text>€4.00</text></svg>
<img src="data:image/png;base64,AAAA" alt="a > b Total">
<h1>FUEL RECEIPT</h1>
<div id="no">Receipt #:<span>GSX-20260102T030405Z-XAAA</span></div>
<table>
<thead><tr><th>What</th><th>How many</th><th>Each</th><th>Sum</th></tr></thead>
<tbody>
<tr><td>Truck</td><td>3</td><td><span>€14.00/truck</span></td><td><span>€42.00</span><span>~$ 46.20</span></td></tr>
<tr><td colspan="3">Subtotal</td><td><span>€42.00</span><span>~$ 46.20</span></td></tr>
<tr><td>Tax</td><td></td><td>12.5%</td><td><span>€5.25</span><span>~$ 5.78</span></td></tr>
<tr class="sum"><td colspan="3">Total</td><td><span class="a">@</span><span class="b">~$ 51.98</span></td></tr>
</tbody></table>
<script>var s = "<tr><td>Total</td><td>€3.00</td></tr>"; if (1 < 2) {}</script>
</body></html>"#;

    fn doc(amount: &str) -> String {
        FUEL.replace('@', amount)
    }

    fn of(html: &str) -> Option<Receipt> {
        parse(&json!({"operator":"Acme Fuels","html":html,"logo":"data:","canPrint":false}))
    }

    fn got(html: &str) -> Read {
        match of(html) {
            Some(Receipt::Read(r)) => *r,
            other => panic!("{other:?}"),
        }
    }

    fn unread(html: &str) -> bool {
        matches!(of(html), Some(Receipt::Unread(_)))
    }

    fn total_of(amount: &str) -> Option<(String, u64)> {
        match of(&doc(amount)) {
            Some(Receipt::Read(r)) => Some((r.currency, r.milli)),
            _ => None,
        }
    }

    #[test]
    fn a_receipt_is_its_kind_operator_and_total() {
        let want = Read {
            number: Some("GSX-20260102T030405Z-XAAA".into()),
            kind: "FUEL".into(),
            operator: "Acme Fuels".into(),
            currency: "€".into(),
            milli: 47_250,
        };
        assert_eq!(got(&doc("€47.25")), want);
        assert_eq!(got(&doc("€47.25").to_uppercase()).milli, 47_250);
    }

    #[test]
    fn what_is_no_receipt_is_nothing_and_what_is_not_understood_says_so() {
        for none in [
            json!(null),
            json!("x"),
            json!({}),
            json!({"operator":"Acme","html":""}),
            json!({"operator":"Acme","html":" \n"}),
            json!({"operator":"Acme","html":null}),
            json!({"operator":"Acme","html":7}),
        ] {
            assert_eq!(parse(&none), None, "{none}");
        }
        for (operator, html) in [
            (json!(null), doc("€1.00")),
            (json!(""), doc("€1.00")),
            (json!(7), doc("€1.00")),
            (json!("a\nb"), doc("€1.00")),
            (json!("Acme"), "nothing in it".to_string()),
            (json!("Acme"), doc("")),
            (json!("Acme"), doc("free")),
            (json!("Acme"), doc("€1.00").replace(">Total<", ">Gesamt<")),
        ] {
            let v = json!({"operator":operator,"html":html});
            assert!(matches!(parse(&v), Some(Receipt::Unread(_))), "{operator}");
        }
        let v = json!({"html":doc("€1.00")});
        assert!(matches!(parse(&v), Some(Receipt::Unread(_))), "no operator");
    }

    #[test]
    fn the_texts_fit_the_wire() {
        let v = json!({"operator":"\u{1F6EB}".repeat(40),"html":doc("€1.00")
            .replace("FUEL RECEIPT -", "VERY LONG GROUND HANDLING RECEIPT -")});
        let Some(Receipt::Read(r)) = parse(&v) else { panic!() };
        assert_eq!(r.operator.encode_utf16().count(), MAX_OPERATOR);
        assert_eq!(r.kind, "VERY LONG GROUND");
    }

    #[test]
    fn the_kind_is_what_the_title_says_before_the_word() {
        let of = |title: &str| got(&doc("€1.00").replace("FUEL RECEIPT - Acme Fuels", title)).kind;
        for (title, want) in [
            ("FUEL RECEIPT - Acme", "FUEL"),
            ("Fuel Delivery Invoice", "Fuel Delivery"),
            ("GROUND HANDLING RECEIPT: Acme", "GROUND HANDLING"),
            ("CREW  BUS\n RECEIPT", "CREW BUS"),
            ("Food &amp; Drink receipt", "Food & Drink"),
            ("RECEIPT - Acme", "Service"),
            ("- RECEIPT", "Service"),
            ("FUEL CALL-OUT FEE", "Service"),
            ("Receipts", "Service"),
            ("", "Service"),
            ("FUEL RECEIPT - The Invoice Company", "FUEL"),
        ] {
            assert_eq!(of(title), want, "{title}");
        }
        let logo = "<svg><title>CATERING RECEIPT</title></svg>";
        let first = doc("€1.00").replace("<title>FUEL", &format!("{logo}<svg /><title>FUEL"));
        assert_eq!(got(&first).kind, "FUEL", "a logo has a title too");
        let two = doc("€1.00").replace("<title>FUEL", "<title>Acme</title><title>FUEL");
        assert_eq!(got(&two).kind, "Service", "the first title is the document's");
        let without = doc("€1.00").replace("<title>FUEL RECEIPT - Acme Fuels</title>", "");
        assert_eq!(got(&without).kind, "Service");
    }

    #[test]
    fn amounts_as_any_country_writes_them() {
        let cases = [
            ("€47.25", "€", 47_250),
            ("$ 8.40", "$", 8_400),
            ("USD 7", "USD", 7_000),
            ("7 USD", "USD", 7_000),
            ("EUR47.25", "EUR", 47_250),
            ("9.876,50 €", "€", 9_876_500),
            ("9.876,50&nbsp;&euro;", "€", 9_876_500),
            ("&#8364;9,876.50", "€", 9_876_500),
            ("&#x20AC; 1,234.5", "€", 1_234_500),
            ("£1,234,567.89", "£", 1_234_567_890),
            ("9 876,50 €", "€", 9_876_500),
            ("9\u{202f}876,50\u{a0}€", "€", 9_876_500),
            ("CHF 1'234.50", "CHF", 1_234_500),
            ("CHF 1’234.50", "CHF", 1_234_500),
            ("₹1,23,456.00", "₹", 123_456_000),
            ("¥1,234", "¥", 1_234_000),
            ("1.234 €", "€", 1_234_000),
            ("1.234.567 €", "€", 1_234_567_000),
            ("€0.500", "€", 500),
            ("12,5 zł", "zł", 12_500),
            ("120 kr", "kr", 120_000),
            ("A$ 12.00", "A$", 12_000),
            ("US$12.00", "US$", 12_000),
            ("€0.00", "€", 0),
            ("€10,000,000.00", "€", 10_000_000_000),
            ("KWD 1,234.500", "KWD", 1_234_500),
        ];
        for (text, cur, milli) in cases {
            assert_eq!(total_of(text), Some((cur.to_string(), milli)), "{text}");
        }
    }

    #[test]
    fn what_is_no_clear_amount_is_not_sent() {
        for text in [
            "47.25",
            "€",
            "-€47.25",
            "€-47.25",
            "~€47.25",
            "€47.25/truck",
            "3 trucks",
            "12.5%",
            // Twelve and a half, or twelve thousand five hundred.
            "KWD 12.500",
            "€47.25 EUR",
            "€1.2345",
            "€1,2,3",
            "€1.23.456,7.8",
            "€12,34.56.78",
            "1'23 €",
            "€1 2",
            "€10,000,000.01",
            "€99999999999999999999",
            "47,25 Euros",
            "WXYZ 5",
            "€47.25 incl. 5.25 tax",
            "€1234,567.00",
            "€1,23,4,567.00",
            "€1,234'567.00",
        ] {
            assert_eq!(total_of(text), None, "{text}");
        }
    }

    #[test]
    fn only_the_row_of_the_total_counts() {
        // A heading: the amount of another row is not taken for it.
        let head = "<tr><th>Item</th><th>Total</th></tr><tr><td>Fuel</td><td>€5.00</td></tr>";
        assert!(unread(head));
        assert_eq!(
            got(&format!("{head}<tr><td>TOTAL :</td><td>€6.00</td></tr>")).milli,
            6_000
        );
        for html in [
            "<tr><th>Total</th></tr><tr><td>€5.00</td></tr>",
            "<tr><th>Total<tr><td>€5.00",
            "<table><thead><tr><th>Total</th></thead><tbody><td>€5.00</td></tbody></table>",
            "<table><thead><th>Total</th></thead><tbody><td>€5.00</td></tbody></table>",
            "<table><th>Total</th><td>€5.00</td></table>",
            "<tr><td>Total</td><td><table><tr><td>€5.00</td></tr></table></td></tr>",
            "<tr><td>Total</td></tr></table><p>€5.00</p>",
            "<tr><td>Total</td></table><td>€5.00</td>",
            "<tr><td>Total</td></thead><td>€5.00</td>",
            "<tr><td>Total</td></tbody><td>€5.00</td>",
            "<tr><td>Total</td></tfoot><td>€5.00</td>",
            "<tr></tr><td>Total</td><td>€5.00</td>",
            // Without a row there is no row of the total.
            "<p>Total</p><p>€5.00</p>",
            "<div>Item</div><div>Total</div><div>Fuel</div><div>€5.00</div>",
            "<tr><td>Subtotal</td><td>€5.00</td></tr>",
            "<tr><td>Total tax</td><td>€5.00</td></tr>",
            "<tr><td>Total<br>tax</td><td>€5.00</td></tr>",
            "<tr><td><span>Total</span><span>tax</span></td><td>€5.00</td></tr>",
        ] {
            assert!(unread(html), "{html}");
        }
        assert_eq!(got("<tr><td>Total<td>€5.00<tr><td>x").milli, 5_000, "no end tags");
        assert_eq!(got("<tr><td>Total<td>€5.00").milli, 5_000);
        let logo = "<tr><td>Total</td><svg></tr><tr></svg><td>€5.00</td></tr>";
        assert_eq!(got(logo).milli, 5_000, "what is in it is no tag of the table");
        assert_eq!(got("<tr><th><b>To</b>tal</th><td>€5.00</td></tr>").milli, 5_000);
        // Two that differ: which one it is, is not known.
        let two = |a: &str, b: &str| format!("<tr><td>Total</td><td>{a}</td></tr><tr><td>Total</td><td>{b}</td></tr>");
        assert!(unread(&two("€5.00", "€6.00")));
        assert!(unread(&two("€5.00", "$5.00")));
        assert!(unread(&two("€5.00", "5 trucks")));
        assert_eq!(got(&two("€5.00", "€5.00")).milli, 5_000);
        assert_eq!(got(&two("", "€5.00")).milli, 5_000);
    }

    #[test]
    fn the_first_cell_with_a_digit_is_the_amount_or_there_is_none() {
        let row = |cells: &[&str]| {
            let cells: String = cells.iter().map(|c| format!("<td>{c}</td>")).collect();
            format!("<tr><td>Total</td>{cells}</tr>")
        };
        assert_eq!(got(&row(&["", "all of it", "€5.00", "$6.00"])).milli, 5_000);
        for cells in [
            vec!["2 trucks", "€5.00"],
            vec!["12.5%", "€5.00"],
            vec!["5.00", "€5.00"],
            vec!["\u{0665}", "€5.00"],
            // A minus, wherever it is.
            vec!["-", "€5.00"],
            vec!["\u{2212}", "€5.00"],
            vec!["\u{2013} €", "€5.00"],
            vec!["-€5.00", "€5.00"],
            vec!["€-5.00"],
            vec!["€5.00-"],
            vec!["\u{2212}€5.00"],
            vec!["(€5.00)"],
            vec!["<span>-</span><span>€5.00</span>"],
            vec!["<b>-</b>€5.00"],
            vec!["- <span>€5.00</span>"],
        ] {
            assert!(unread(&row(&cells)), "{cells:?}");
        }
    }

    #[test]
    fn a_number_is_whole_over_tags_and_comments() {
        let of = |cell: &str| {
            let html = format!("<tr><td>Total</td><td>{cell}</td></tr>");
            match of(&html) {
                Some(Receipt::Read(r)) => Some(r.milli),
                _ => None,
            }
        };
        for cell in [
            "€<b>1234</b>.50",
            "<i>€</i>1234<!-- x -->.50",
            "€1<!-- x -->234.50",
            "€1,<!---->234<wbr>.<small>50</small>",
            "<span>€</span><span>1234</span><span>.50</span>",
            "€1<span>,234.50</span>",
            "<span>€1234.50</span><span>~$ 1357.95</span>",
            "<span> €1234.50 </span> <span>(&asymp;$1357.95)</span>"
                .replace("&asymp;", "\u{2248}")
                .as_str(),
            "<span>1.234,50 €</span><span>1.357,95 $</span>",
            "<div>€1234.50</div><div>~$ 1357.95</div>",
            "€1234.50<br>$1357.95",
            "<div><span>€1234.50</span></div>",
            "<p>€1234.50</p>",
            "<svg><title>9</title></svg>€1234.50",
        ] {
            assert_eq!(of(cell), Some(1_234_500), "{cell}");
        }
        for cell in [
            // Cents set small, or two texts: what the number is, is not sure.
            "€1234<sup>50</sup>",
            "€1234<small>50</small>",
            "<span>€1234</span><span>50</span>",
            "€1234.50<a>1</a>",
            "€1<b>234</b>.50",
            "€1<b></b>234.50",
            "€1<wbr>234.50",
            "€1<b><!-- x --><i>234.50</i></b>",
            "<span>€1234.5</span><b>0</b>",
            "<span>€1234.50</span><span>1357.95 $</span>",
            "€1<br>234",
            "<p>€1</p><p>234.50</p>",
            "<span>€1</span> <span>234</span>",
            "<span>€1 </span><span>234</span>",
            "<span>€1234.50</span><span>incl. tax</span>",
            "<span>€1234.50</span><span>5 trucks</span>",
            "<s>€2000</s> €1234.50",
            "<s>€2000</s> $1234.50",
            "<del>€2000</del><br>$1234.50",
            "€2000<br>€1234.50",
            "<b>€1</b> €2",
            "<span>€</span><br><span>1234</span>",
        ] {
            assert_eq!(of(cell), None, "{cell}");
        }
    }

    #[test]
    fn a_code_is_one_of_the_listed() {
        for code in ["EUR", "USD", "JPY", "CHF", "XPF", "AED", "ZWG"] {
            assert_eq!(total_of(&format!("{code} 7")), Some((code.into(), 7_000)));
        }
        for word in [
            "PAX", "KGS", "VAT", "QTY", "ULD", "eur", "Eur", "AED AFN", "XXX", "ED A",
        ] {
            assert_eq!(total_of(&format!("7 {word}")), None, "{word}");
        }
        assert!(CODES
            .split(' ')
            .all(|c| c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase())));
        assert_eq!(CODES.split(' ').count(), 155);
    }

    #[test]
    fn scripts_styles_comments_and_tags_are_no_text() {
        let row = "<tr><td>Total</td><td>€5.00</td></tr>";
        for wrap in [
            ("<script>", "</script>"),
            ("<SCRIPT type='x'>", "</Script>"),
            ("<style>", "</style>"),
            ("<style media=\"a>b\">", "</style >"),
            ("<!--", "-->"),
            ("<a title=\"", "\">"),
            ("<a title='", "'>"),
            ("<title>", "</title>"),
            ("<svg>", "</svg>"),
            ("<svg><svg></svg>", "</svg>"),
            ("<svg a=\">\"><svg/><g><svg>", "</svg></g></SVG>"),
        ] {
            let hidden = format!("{}{row}{}", wrap.0, wrap.1);
            assert!(unread(&format!("<p>x</p>{hidden}")), "{wrap:?}");
            let shown = format!("{hidden}{}", row.replace('5', "6"));
            assert_eq!(got(&shown).milli, 6_000, "{wrap:?}");
        }
        // What never ends hides the rest.
        for open in ["<script>", "<style>", "<!--", "<a title=\""] {
            assert!(unread(&format!("{open}{row}")), "{open}");
        }
        assert_eq!(got(&format!("<p>1 < 2 and it's so</p>{row}")).milli, 5_000);
        assert_eq!(got("<tr><td>Total</td><td>€5.00\u{0}\u{1}\u{2}</td></tr>").milli, 5_000);
        // A document that is broken is read as far as it goes.
        assert_eq!(got(&format!("{row}<")).milli, 5_000);
        assert_eq!(got(&format!("{row}<td")).milli, 5_000);
        assert_eq!(got(&format!("&&amp;&#xZZ;&#1114112;&{row}&")).milli, 5_000);
    }

    #[test]
    fn a_receipt_of_a_megabyte_is_read_at_once_and_nothing_of_it_is_kept() {
        let logo = "A".repeat(1_000_000);
        let html = doc("€47.25").replace("base64,AAAA", &format!("base64,{logo}"));
        assert!(html.len() > 1_000_000);
        let t0 = std::time::Instant::now();
        let r = got(&html);
        assert_eq!(r.milli, 47_250);
        assert!(format!("{r:?}").len() < 300);
        // And what could take for ever.
        for c in [
            "<",
            "&",
            "<a ",
            "<script",
            "</",
            "Total ",
            "<!-",
            "<tr>",
            "<td>",
            "<svg>",
            "<svg/>",
            "<span>1",
            "<tr><td>Total</td><td>1</td></tr>",
            "<tr><td>Total</td><td>€1</td></tr>",
        ] {
            let _ = of(&c.repeat(1_000_000 / c.len()));
        }
        assert!(t0.elapsed().as_secs() < 20, "{:?}", t0.elapsed());
        assert!(unread(&format!("{}{}", " ".repeat(MAX_HTML), doc("€1.00"))));
    }

    #[test]
    fn the_number_is_behind_its_label() {
        let of = |label: &str| {
            let html = doc("€1.00");
            let (a, rest) = html.split_once("<div id=\"no\">").unwrap();
            let (_, b) = rest.split_once("</div>").unwrap();
            got(&format!("{a}<div>{label}</div>{b}")).number
        };
        assert_eq!(of("Receipt #: A-1").as_deref(), Some("A-1"));
        assert_eq!(of("Invoice #:<b>A-1</b>").as_deref(), Some("A-1"));
        assert_eq!(of("RECEIPT #A-1").as_deref(), Some("A-1"));
        for none in ["", "Number: A-1", "Receipt #: \u{e9}", "Receipt #: two words"] {
            assert_eq!(of(none), None, "{none}");
        }
        assert_eq!(of(&format!("Receipt #: {}", "1".repeat(65))), None);
    }

    fn bill(number: Option<&str>, milli: u64) -> Read {
        Read {
            number: number.map(String::from),
            kind: "FUEL".into(),
            operator: "Acme Fuels".into(),
            currency: "€".into(),
            milli,
        }
    }

    /// 2 January 2026 03:04:05 UTC, the time in `NUMBER`.
    const AT: u64 = 1_767_323_045_000;
    const NUMBER: &str = "GSX-20260102T030405Z-XAAA";
    const DAY: u64 = 24 * 3_600_000;

    #[test]
    fn one_per_number_with_the_time_in_it() {
        let mut b = Bills::default();
        assert_eq!(b.add(bill(Some(NUMBER), 47_250), Some("XBBB"), AT + 900), Added::New);
        assert_eq!(b.add(bill(Some(NUMBER), 47_250), Some("XBBB"), AT + 2_000), Added::Same);
        assert_eq!(b.add(bill(Some(NUMBER), 99_000), None, AT + 3_000), Added::Same);
        let want = json!([{"at":AT,"apt":"XAAA","k":"FUEL","op":"Acme Fuels","cur":"€","amt":47.25}]);
        assert_eq!(json!(b.list()), want, "the airport of its number");
        // A Connector that restarted gives it the same time.
        let mut again = Bills::default();
        again.add(bill(Some(NUMBER), 47_250), None, AT + 7_200_000);
        assert_eq!(again.list(), b.list());
        let n = Some("GSX-20260102T030406Z-XAAA");
        assert_eq!(
            b.add(bill(n, 47_250), None, AT + 4_000),
            Added::New,
            "the same amount again"
        );
        let ats: Vec<u64> = b.list().iter().map(|x| x.at).collect();
        assert_eq!(ats, [AT, AT + 1_000], "the newest last");
        // One from before, looked at again, goes before them.
        let n = Some("GSX-20260102T030400Z-XAAA");
        assert_eq!(b.add(bill(n, 1), None, AT + 5_000), Added::New);
        let ats: Vec<u64> = b.list().iter().map(|x| x.at).collect();
        assert_eq!(ats, [AT - 5_000, AT, AT + 1_000]);
        b.reset();
        assert_eq!(b.add(bill(n, 47_250), None, AT), Added::New);
        assert_eq!(b.list().len(), 1);
    }

    #[test]
    fn a_time_over_a_day_away_or_none_is_the_time_it_came() {
        let at = |number: Option<&str>, now: u64| {
            let mut b = Bills::default();
            b.add(bill(number, 1), Some("XBBB"), now);
            b.list()[0].at
        };
        for now in [AT - DAY, AT - 1, AT, AT + 1, AT + DAY] {
            assert_eq!(at(Some(NUMBER), now), AT, "{now}");
        }
        for now in [0, AT - DAY - 1, AT + DAY + 1, AT + 400 * DAY] {
            assert_eq!(at(Some(NUMBER), now), now, "{now}");
        }
        for n in [
            None,
            Some("A-1"),
            Some("GSX-20260102T030405-XAAA"),
            Some("GSX-20260102T250405Z-XAAA"),
            Some("GSX-20261302T030405Z-XAAA"),
            Some("gsx-20260102T030405Z-XAAA"),
        ] {
            assert_eq!(at(n, AT + 7), AT + 7, "{n:?}");
        }
    }

    #[test]
    fn the_airport_is_that_of_a_number_as_gsx_makes_it_only() {
        let apt = |number: &str| {
            let mut b = Bills::default();
            b.add(bill(Some(number), 1), Some("XBBB"), AT);
            b.list()[0].apt.clone()
        };
        for (n, want) in [
            (NUMBER, "XAAA"),
            ("GSX-20260102T030405Z-X1A2", "X1A2"),
            ("GSX-20261302T990405Z-XAAA", "XAAA"),
            ("GSX-20260102T030405Z-1AAA", "XBBB"),
            ("GSX-20260102T030405Z-xaaa", "XBBB"),
            ("GSX-20260102T030405Z-XAA", "XBBB"),
            ("GSX-20260102T030405Z-XAAAA", "XBBB"),
            ("GSX-20260102T030405Z-X-AAAA", "XBBB"),
            ("GSX-2026010T2030405Z-XAAA", "XBBB"),
            ("GSX-20260102T0304050Z-XAAA", "XBBB"),
            ("GSX-20260102T03040Z-XAAA", "XBBB"),
            ("GSX-2026o102T030405Z-XAAA", "XBBB"),
            ("GSX-20260102T03o405Z-XAAA", "XBBB"),
            ("GSX-20260102T030405-XAAA", "XBBB"),
            ("GSX-2026010T030405Z-XAAA", "XBBB"),
            ("GSX-202601021T030405Z-XAAA", "XBBB"),
            ("GSX-20260102T030405Z-XA_1", "XBBB"),
            ("INV-XAAA", "XBBB"),
            ("12345-FUEL", "XBBB"),
            ("XAAA", "XBBB"),
        ] {
            assert_eq!(apt(n), want, "{n}");
        }
    }

    #[test]
    fn one_that_does_not_go_out_is_news_once() {
        let mut b = Bills::default();
        let key = |html: &str| match of(html) {
            Some(Receipt::Unread(k)) => k,
            other => panic!("{other:?}"),
        };
        let a = key(&doc("a lot"));
        assert_eq!(a, NUMBER);
        assert!(b.unread(a.clone()) && !b.unread(a));
        // Without a number it is told by all of it.
        let (x, y) = (key("<p>x</p>"), key("<p>y</p>"));
        assert!(x.len() <= 16 && x != y && x == key("<p>x</p>"));
        assert!(b.unread(x.clone()) && b.unread(y) && !b.unread(x));
        assert_eq!(b.add(bill(Some("A-1"), 1), None, 1), Added::Nowhere);
        assert_eq!(b.add(bill(Some("A-1"), 1), None, 1), Added::Same);
        for i in 0..200 {
            b.unread(i.to_string());
        }
        assert!(b.told.len() <= MAX_SEEN);
        b.reset();
        assert!(b.unread("1".into()));
        assert!(b.list().is_empty());
    }

    #[test]
    fn without_a_number_it_is_known_by_what_it_says() {
        let mut b = Bills::default();
        assert_eq!(b.add(bill(None, 1), Some("XAAA"), 1), Added::New);
        assert_eq!(b.add(bill(None, 1), Some("xaaa "), 2), Added::Same);
        assert_eq!(b.add(bill(None, 2), Some("XAAA"), 3), Added::New);
        assert_eq!(b.add(bill(None, 1), Some("XBBB"), 4), Added::New);
        let apts: Vec<&str> = b.list().iter().map(|x| x.apt.as_str()).collect();
        assert_eq!(apts, ["XAAA", "XAAA", "XBBB"]);
    }

    #[test]
    fn at_no_airport_it_waits_until_gsx_gives_it_again() {
        for n in [None, Some("A-1"), Some("12345"), Some("A-TOOLONG")] {
            let mut b = Bills::default();
            assert_eq!(b.add(bill(n, 1), None, 1), Added::Nowhere);
            assert_eq!(b.add(bill(n, 1), Some("AMS"), 1), Added::Same, "no such airport");
            assert!(b.list().is_empty());
            assert_eq!(b.add(bill(n, 1), Some("XAAA"), 2), Added::New);
        }
    }

    #[test]
    fn at_most_eight_go_out_and_an_older_one_does_not_come_back() {
        let mut b = Bills::default();
        for i in 0..70u64 {
            b.add(bill(Some(&format!("N-{i}")), i), Some("XAAA"), i);
        }
        let ats: Vec<u64> = b.list().iter().map(|x| x.at).collect();
        assert_eq!(ats, (62..70).collect::<Vec<_>>());
        assert_eq!(b.add(bill(Some("N-6"), 6), Some("XAAA"), 99), Added::Same);
        assert!(b.seen.len() <= MAX_SEEN);
    }
}
