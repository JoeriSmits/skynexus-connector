//! GSX's receipts, cut down on arrival to what SkyNexus shows: what it is
//! for, the operator and the total. A receipt is an HTML document of 33 KB to
//! 1 MB (mostly the operator's logo and the styles), so it is read as text:
//! scripts, styles and tags are removed first. One that is not understood is
//! said to be so and nothing of it is kept, as a wrong amount is worse than
//! none. GSX gives a receipt again, after a reconnect or when the pilot looks
//! at it, so each number counts once ([`Bills`], which the runner owns).

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::block::icao;
use super::msg::clean;

/// The most the EFB takes, and of each of its texts.
const MAX: usize = 8;
const MAX_KIND: usize = 16;
const MAX_OPERATOR: usize = 24;
const MAX_CURRENCY: usize = 3;
const MAX_MILLI: u64 = 10_000_000_000;
/// Numbers kept to know a receipt by.
const MAX_SEEN: usize = 64;
const MAX_NUMBER: usize = 64;
/// A document over this is not read.
const MAX_HTML: usize = 8 * 1024 * 1024;

/// What a message of GSX has for a receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Receipt {
    Read(Box<Read>),
    /// Not understood.
    Unread,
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
    /// Epoch ms, when it was first seen.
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
    Some(read(v, html).map_or(Receipt::Unread, |r| Receipt::Read(Box::new(r))))
}

fn read(v: &Value, html: &str) -> Option<Read> {
    if html.len() > MAX_HTML {
        return None;
    }
    let operator = clean(v.get("operator")?.as_str()?, MAX_OPERATOR)?;
    let doc = Doc::of(html);
    let (currency, milli) = total(&doc.texts)?;
    let kind = kind(&doc.title).unwrap_or_else(|| "Service".into());
    let number = number(&doc.texts);
    Some(Read {
        number,
        kind,
        operator,
        currency,
        milli,
    })
}

/// A piece of the document.
#[derive(Debug, PartialEq, Eq)]
enum Piece {
    Text(String),
    /// A table row ends (or another begins).
    Row,
}

/// The texts of a document, without the tags between them.
#[derive(Debug, Default)]
struct Doc {
    title: String,
    texts: Vec<Piece>,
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

impl Doc {
    fn of(html: &str) -> Doc {
        let mut d = Doc::default();
        let mut rest = html;
        let mut in_title = false;
        while !rest.is_empty() {
            let at = rest.find('<').unwrap_or(rest.len());
            let (text, from) = rest.split_at(at);
            if in_title {
                d.title += &decode(text);
            } else {
                d.push(text);
            }
            if from.is_empty() {
                break;
            }
            // A "<" that begins no tag is text.
            if !from[1..].starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?')) {
                rest = &from[1..];
                continue;
            }
            if from.starts_with("<!--") {
                rest = find(from, "-->").map_or("", |i| &from[i + 3..]);
                continue;
            }
            let end = tag_end(from);
            let (tag, after) = from.split_at(end);
            rest = after;
            let name = tag[1..].trim_end_matches('>');
            let close = name.starts_with('/');
            let name: String = {
                let letters = name.trim_start_matches('/').chars();
                letters.take_while(char::is_ascii_alphanumeric).collect()
            };
            match name.to_ascii_lowercase().as_str() {
                // Up to its end: what is in there is no text.
                skip @ ("script" | "style") if !close => {
                    let end = find(rest, &format!("</{skip}"));
                    rest = end.map_or("", |i| &rest[i..]);
                }
                "title" => in_title = !close && d.title.is_empty(),
                "tr" => d.texts.push(Piece::Row),
                _ => {}
            }
        }
        d
    }

    fn push(&mut self, text: &str) {
        let text = decode(text);
        let words: Vec<&str> = text.split_whitespace().collect();
        if !words.is_empty() {
            self.texts.push(Piece::Text(words.join(" ")));
        }
    }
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
fn number(texts: &[Piece]) -> Option<String> {
    let is = |s: &str| ["receipt #", "invoice #"].iter().any(|w| find(s, w) == Some(0));
    let at = texts.iter().position(|p| matches!(p, Piece::Text(s) if is(s)))?;
    let of = |p: Option<&Piece>| match p {
        Some(Piece::Text(s)) => Some(s.clone()),
        _ => None,
    };
    let label = of(texts.get(at))?;
    let same = label.split_once('#')?.1.trim_start_matches(':').trim().to_string();
    let n = Some(same).filter(|s| !s.is_empty()).or_else(|| of(texts.get(at + 1)))?;
    let ok = n.len() <= MAX_NUMBER && n.bytes().all(|b| b.is_ascii_graphic());
    ok.then_some(n)
}

/// The first amount in the row of the total. None when there is none, or
/// another one in another row of that name.
fn total(texts: &[Piece]) -> Option<(String, u64)> {
    let mut found: Option<(String, u64)> = None;
    for (i, p) in texts.iter().enumerate() {
        let Piece::Text(label) = p else { continue };
        if !label.trim_end_matches(':').trim_end().eq_ignore_ascii_case("total") {
            continue;
        }
        let row = texts[i + 1..].iter().map_while(|p| match p {
            Piece::Text(s) => Some(s),
            Piece::Row => None,
        });
        // A document without rows goes on; the amount is right behind.
        let Some(a) = row.take(3).find_map(|s| amount(s)) else {
            continue;
        };
        if found.as_ref().is_some_and(|f| *f != a) {
            return None;
        }
        found = Some(a);
    }
    found
}

/// "€16.88", "1.234,56 €", "USD 5": the currency and the thousandths.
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

/// A sign, a code of three capitals, or one of the abbreviations in letters:
/// not any word, as "11 pax" is no amount.
fn is_currency(s: &str) -> bool {
    const LETTERS: [&str; 14] = [
        "kr", "kr.", "Kr", "zł", "Kč", "Ft", "lei", "Fr", "Fr.", "R", "Rs", "RM", "Rp", "S/.",
    ];
    let sign = |c: char| matches!(c, '$' | '£' | '¥' | '₣' | '\u{20A0}'..='\u{20CF}' | '฿' | '﷼');
    let code = s.len() == 3 && s.bytes().all(|b| b.is_ascii_uppercase());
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
            // "1.234" and "1,234,567", but "0.500" and "1 234,567".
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
    /// It was there already.
    Same,
    /// GSX has no airport.
    Nowhere,
}

/// The receipts that go out: one per number, the newest last.
#[derive(Debug, Default)]
pub struct Bills {
    list: Vec<GsxBill>,
    seen: VecDeque<String>,
}

impl Bills {
    /// `airport`: the one GSX has; the receipt's own number goes before, as
    /// GSX can give a receipt of the airport the aircraft left.
    pub fn add(&mut self, r: Read, airport: Option<&str>, epoch_ms: u64) -> Added {
        let of = r.number.as_deref().and_then(|n| n.rsplit('-').next()).and_then(icao);
        let Some(apt) = of.or_else(|| airport.and_then(icao)) else {
            return Added::Nowhere;
        };
        let amt = r.milli as f64 / 1_000.0;
        let what = || format!("{apt} {} {} {} {amt}", r.kind, r.operator, r.currency);
        let key = r.number.clone().unwrap_or_else(what);
        if self.seen.contains(&key) {
            return Added::Same;
        }
        self.seen.push_back(key);
        if self.seen.len() > MAX_SEEN {
            self.seen.pop_front();
        }
        self.list.push(GsxBill {
            at: epoch_ms,
            apt,
            k: r.kind,
            op: r.operator,
            cur: r.currency,
            amt,
        });
        if self.list.len() > MAX {
            self.list.remove(0);
        }
        Added::New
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

    const CATERING: &str = r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<title>CATERING RECEIPT - Acme Catering</title>
<style>.total::after { content: "Total"; } /* <td>Total</td><td>€1.00</td> */</style>
</head><body class="">
<!-- <tr><td>Total</td><td>€2.00</td></tr> -->
<img class="logo" src="data:image/png;base64,AAAA" alt="a > b Total">
<h1>CATERING RECEIPT</h1>
<div class="receipt-id">Receipt #:<span class="receipt-id-num">GSX-20260101T101010Z-XAAA</span></div>
<div class="name"><div class="primary">Example Air</div></div>
<table class="items">
<thead><tr><th>Item</th><th>Qty</th><th>Unit Price</th><th>Amount</th></tr></thead>
<tbody>
<tr><td class="item">Beverages</td><td><span>11 pax</span></td><td><span>€1.00/pax</span><span>~$1.10/pax</span></td>
<td class="amount"><span class="primary">€11.00</span><span class="secondary">~$ 12.10</span></td></tr>
<tr class="subtotal"><td colspan="3">Subtotal</td><td><span>€11.00</span><span>~$ 12.10</span></td></tr>
<tr class="tax-item"><td>VAT</td><td></td><td>21%</td><td><span>€2.31</span><span>~$ 2.54</span></td></tr>
<tr class="total"><td colspan="3" class="summary-label">Total</td><td class="amount"><span class="primary">@</span><span class="secondary">~$ 14.64</span></td></tr>
</tbody></table>
<div>1 USD = 0.9091 EUR &nbsp;&middot;&nbsp; Generated</div>
<script>var s = "<tr><td>Total</td><td>€3.00</td></tr>"; if (1 < 2) {}</script>
</body></html>"#;

    fn doc(amount: &str) -> String {
        CATERING.replace('@', amount)
    }

    fn of(html: &str) -> Option<Receipt> {
        parse(&json!({"operator":"Acme Catering","html":html,"logo":"data:","canPrint":false}))
    }

    fn got(html: &str) -> Read {
        match of(html) {
            Some(Receipt::Read(r)) => *r,
            other => panic!("{other:?}"),
        }
    }

    fn unread(html: &str) -> bool {
        of(html) == Some(Receipt::Unread)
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
            number: Some("GSX-20260101T101010Z-XAAA".into()),
            kind: "CATERING".into(),
            operator: "Acme Catering".into(),
            currency: "€".into(),
            milli: 13_310,
        };
        assert_eq!(got(&doc("€13.31")), want);
        assert_eq!(got(&doc("€13.31").to_uppercase()).milli, 13_310);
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
            assert_eq!(parse(&v), Some(Receipt::Unread), "{operator}");
        }
        assert_eq!(
            parse(&json!({"html":doc("€1.00")})),
            Some(Receipt::Unread),
            "no operator"
        );
    }

    #[test]
    fn the_texts_fit_the_wire() {
        let v = json!({"operator":"\u{1F6EB}".repeat(40),"html":doc("€1.00")
            .replace("CATERING RECEIPT -", "VERY LONG GROUND HANDLING RECEIPT -")});
        let Some(Receipt::Read(r)) = parse(&v) else { panic!() };
        assert_eq!(r.operator.encode_utf16().count(), MAX_OPERATOR);
        assert_eq!(r.kind, "VERY LONG GROUND");
    }

    #[test]
    fn the_kind_is_what_the_title_says_before_the_word() {
        let of = |title: &str| got(&doc("€1.00").replace("CATERING RECEIPT - Acme Catering", title)).kind;
        for (title, want) in [
            ("CATERING RECEIPT - Acme", "CATERING"),
            ("Fuel Delivery Invoice", "Fuel Delivery"),
            ("GROUND HANDLING RECEIPT: Acme", "GROUND HANDLING"),
            ("CREW  BUS\n RECEIPT", "CREW BUS"),
            ("Food &amp; Drink receipt", "Food & Drink"),
            ("RECEIPT - Acme", "Service"),
            ("- RECEIPT", "Service"),
            ("FUEL CALL-OUT FEE", "Service"),
            ("Receipts", "Service"),
            ("", "Service"),
            ("CATERING RECEIPT - The Invoice Company", "CATERING"),
        ] {
            assert_eq!(of(title), want, "{title}");
        }
        let without = doc("€1.00").replace("<title>CATERING RECEIPT - Acme Catering</title>", "");
        assert_eq!(got(&without).kind, "Service");
    }

    #[test]
    fn amounts_as_any_country_writes_them() {
        let cases = [
            ("€16.88", "€", 16_880),
            ("$ 15.29", "$", 15_290),
            ("USD 5", "USD", 5_000),
            ("5 USD", "USD", 5_000),
            ("EUR16.88", "EUR", 16_880),
            ("1.234,56 €", "€", 1_234_560),
            ("1.234,56&nbsp;&euro;", "€", 1_234_560),
            ("&#8364;1,234.56", "€", 1_234_560),
            ("&#x20AC; 1,234.5", "€", 1_234_500),
            ("£1,234,567.89", "£", 1_234_567_890),
            ("1 234,56 €", "€", 1_234_560),
            ("1\u{202f}234,56\u{a0}€", "€", 1_234_560),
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
            "16.88",
            "€",
            "-€16.88",
            "€-16.88",
            "~€16.88",
            "€16.88/pax",
            "11 pax",
            "21%",
            // Twelve and a half, or twelve thousand five hundred.
            "KWD 12.500",
            "€16.88 EUR",
            "€1.2345",
            "€1,2,3",
            "€1.23.456,7.8",
            "€12,34.56.78",
            "1'23 €",
            "€1 2",
            "€10,000,000.01",
            "€99999999999999999999",
            "16,88 Euros",
            "WXYZ 5",
            "€16.88 incl. 2.93 VAT",
            "€1234,567.00",
            "€1,23,4,567.00",
            "€1,234'567.00",
        ] {
            assert_eq!(total_of(text), None, "{text}");
        }
    }

    #[test]
    fn only_the_row_of_the_total_counts() {
        // In a table the amount of another row is not taken for it.
        let html = "<tr><th>Item</th><th>Total</th></tr><tr><td>Fuel</td><td>€5.00</td></tr>";
        assert!(unread(html));
        assert_eq!(
            got(&format!("{html}<tr><td>TOTAL:</td><td>€6.00</td></tr>")).milli,
            6_000
        );
        assert!(unread("<tr><th>Total</th></tr><tr><td>€5.00</td></tr>"));
        // Cells in between that are no amount.
        let html = "<tr><td>Total</td><td>2 trucks</td><td>€5.00</td><td>$6.00</td></tr>";
        assert_eq!(got(html).milli, 5_000);
        // Without a table, right behind it.
        assert_eq!(got("<p>Total :</p><p>€5.00</p>").milli, 5_000);
        assert!(unread("<p>Total</p><p>a</p><p>b</p><p>c</p><p>€5.00</p>"));
        // Two that differ: which one it is, is not known.
        let two = |a: &str, b: &str| format!("<tr><td>Total</td><td>{a}</td></tr><tr><td>Total</td><td>{b}</td></tr>");
        assert!(unread(&two("€5.00", "€6.00")));
        assert!(unread(&two("€5.00", "$5.00")));
        assert_eq!(got(&two("€5.00", "€5.00")).milli, 5_000);
        assert!(unread("<tr><td>Subtotal</td><td>€5.00</td></tr>"));
        assert!(unread("<tr><td>Total tax</td><td>€5.00</td></tr>"));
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
        // A document that is broken is read as far as it goes.
        assert_eq!(got(&format!("{row}<")).milli, 5_000);
        assert_eq!(got(&format!("{row}<td")).milli, 5_000);
        assert_eq!(got(&format!("&&amp;&#xZZ;&#1114112;&{row}&")).milli, 5_000);
    }

    #[test]
    fn a_receipt_of_a_megabyte_is_read_at_once_and_nothing_of_it_is_kept() {
        let logo = "A".repeat(1_000_000);
        let html = doc("€13.31").replace("base64,AAAA", &format!("base64,{logo}"));
        assert!(html.len() > 1_000_000);
        let t0 = std::time::Instant::now();
        let r = got(&html);
        assert_eq!(r.milli, 13_310);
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
            "<p>Total</p>",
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
            let (a, rest) = html.split_once("<div class=\"receipt-id\">").unwrap();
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
            kind: "CATERING".into(),
            operator: "Acme Catering".into(),
            currency: "€".into(),
            milli,
        }
    }

    #[test]
    fn one_per_number_with_the_moment_it_was_first_seen() {
        let mut b = Bills::default();
        let n = Some("GSX-20260101T101010Z-XAAA");
        assert_eq!(b.add(bill(n, 13_310), Some("XBBB"), 1_000), Added::New);
        assert_eq!(b.add(bill(n, 13_310), Some("XBBB"), 2_000), Added::Same);
        assert_eq!(b.add(bill(n, 99_000), None, 3_000), Added::Same);
        let want = json!([{"at":1_000,"apt":"XAAA","k":"CATERING","op":"Acme Catering","cur":"€","amt":13.31}]);
        assert_eq!(json!(b.list()), want, "the airport of its number");
        let n = Some("GSX-20260101T101011Z-XAAA");
        assert_eq!(b.add(bill(n, 13_310), None, 4_000), Added::New, "the same amount again");
        let ats: Vec<u64> = b.list().iter().map(|x| x.at).collect();
        assert_eq!(ats, [1_000, 4_000], "the newest last");
        b.reset();
        assert_eq!(b.add(bill(n, 13_310), None, 5_000), Added::New);
        assert_eq!(b.list().len(), 1);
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
        let mut b = Bills::default();
        for n in [None, Some("A-1"), Some("12345"), Some("A-TOOLONG")] {
            assert_eq!(b.add(bill(n, 1), None, 1), Added::Nowhere);
            assert_eq!(b.add(bill(n, 1), Some("AMS"), 1), Added::Nowhere, "no such airport");
        }
        assert!(b.list().is_empty());
        assert_eq!(b.add(bill(Some("A-1"), 1), Some("XAAA"), 2), Added::New);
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
