//! Invoices as PDF files, for the download link and as mail attachments.
//!
//! `templates/invoice.pdf.txt` writes the document as marked-up lines, with the same data and
//! translations as the invoice page; `render` lays those lines out. Each line starts with a marker:
//! `# ` title, `* ` bold, `. ` normal, `~ ` small and grey, `- ` list item, `@ ` a QR code of the
//! line's text (each `|` in it stands for a line break); `---` is a rule and
//! `_` a gap. Text behind a tab goes right-aligned to the right margin (amounts).
//!
//! A theme styles the document with `! ` lines, each valid from there on: `! color 0.1 0.2 0.4`
//! (text colour as red, green and blue from 0 to 1), `! rule 0.7 0.7 0.7` (colour of the rules),
//! `! title 17` and `! text 10` (sizes in points; small print is one point below the text).
//! `! logo logo.jpg 120` puts a JPEG file from the theme's `static/` folder at the right margin,
//! its top at the height of the next line, 120 points wide; the text is not moved by it.

use crate::settings::Settings;
use crate::{i18n, web, App};
use anyhow::Result;

/// A4 in points (1/72 inch).
const PAGE: (f32, f32) = (595.0, 842.0);
const MARGIN: f32 = 56.0;
/// Room kept free on the right for the text behind a tab.
const AMOUNT_COLUMN: f32 = 110.0;

/// Helvetica's glyph widths for ' ' to '~', in 1/1000 of the font size.
#[rustfmt::skip]
const WIDTHS: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278,
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556,
    1015, 667, 667, 722, 722, 667, 611, 778, 722, 278, 500, 667, 556, 833, 722, 778,
    667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 278, 278, 278, 469, 556,
    333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500, 222, 833, 556, 556,
    556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584,
];

/// Letters the fonts lack, each followed by the plain letter printed in its place: a name on an
/// invoice reads "Lukasz Dvorak" then, not "?ukasz Dvo?ák".
const PLAIN: &str = "ĄAąaĆCćcČCčcĎDďdĐDđdĘEęeĚEěeĞGğgİIıiŁLłlŃNńnŇNňnŐOőoŘRřrŚSśsŞSşsȘSșsŤTťtŢTţtȚTțtŮUůuŰUűuŹZźzŻZżzĂAăaĀAāaĒEēeĪIīiŌOōoŪUūu";

/// The character's code in the fonts' encoding (WinAnsi: Latin-1 plus a few signs), '?' if it has none.
fn encode(c: char) -> u8 {
    match c {
        ' '..='~' | '\u{a0}'..='\u{ff}' => c as u8,
        '€' => 0x80,
        '‚' => 0x82,
        '„' => 0x84,
        '…' => 0x85,
        '‘' => 0x91,
        '’' => 0x92,
        '“' => 0x93,
        '”' => 0x94,
        '•' => 0x95,
        '–' => 0x96,
        '—' => 0x97,
        'Š' => 0x8A,
        'š' => 0x9A,
        'Ž' => 0x8E,
        'ž' => 0x9E,
        'Œ' => 0x8C,
        'œ' => 0x9C,
        // The fonts have no arrows; the angle quotes point the same way.
        '→' => 0xBB,
        '←' => 0xAB,
        _ => PLAIN.chars().step_by(2).zip(PLAIN.chars().skip(1).step_by(2)).find(|pair| pair.0 == c).map_or(b'?', |pair| pair.1 as u8),
    }
}

#[test]
fn letters_the_fonts_lack_print_plain() {
    let printed = |s: &str| s.chars().map(|c| encode(c) as char).collect::<String>();
    assert_eq!(printed("Łukasz Dvořák, Şimşek, Őry"), "Lukasz Dvorák, Simsek, Ory");
    assert_eq!((encode('Š'), encode('ž'), encode('œ')), (0x8A, 0x9E, 0x9C));
    assert_eq!(PLAIN.chars().count() % 2, 0);
    assert!(PLAIN.chars().skip(1).step_by(2).all(|c| c.is_ascii_alphabetic()));
}

#[test]
fn arrows_have_a_stand_in() {
    assert_eq!((encode('→'), encode('←'), encode('»'), encode('☃')), (0xBB, 0xAB, 0xBB, b'?'));
}

/// Width of a text in points. Exact for ASCII in the regular font and for amounts in both fonts;
/// close enough for wrapping otherwise.
fn width(text: &str, size: f32) -> f32 {
    let units: u32 = text
        .chars()
        .map(|c| match c {
            ' '..='~' => WIDTHS[c as usize - 32] as u32,
            '\u{a0}' => 278,
            'Ä' | 'À'..='Å' | 'È'..='Ë' => 667,
            'Ö' | 'Ò'..='Õ' => 778,
            'Ü' | 'Ù'..='Û' => 722,
            'ß' => 611,
            '„' | '“' | '”' => 333,
            _ => 556,
        })
        .sum();
    units as f32 * size / 1000.0
}

/// Breaks a text into lines that fit `max` points. A single word longer than that (a web
/// address, a name without blanks) is cut where the line ends instead of running off the page.
fn wrap(text: &str, size: f32, max: f32) -> Vec<String> {
    let mut lines = vec![String::new()];
    for mut word in text.split_whitespace() {
        loop {
            let last = lines.last_mut().expect("starts with one line");
            let joined = if last.is_empty() { word.to_owned() } else { format!("{last} {word}") };
            if width(&joined, size) <= max {
                *last = joined;
                break;
            }
            if last.is_empty() {
                // At least one character per line, so that this ends even on a line too narrow for any.
                let first = word.chars().next().map_or(0, char::len_utf8);
                let cut = word.char_indices().map(|(at, c)| at + c.len_utf8()).take_while(|end| width(&word[..*end], size) <= max).last().unwrap_or(first);
                *last = word[..cut].to_owned();
                word = &word[cut..];
                if word.is_empty() {
                    break;
                }
            }
            lines.push(String::new());
        }
    }
    lines
}

/// Width, height and colour space of a JPEG picture, if a PDF can show it as it is.
fn jpeg(data: &[u8]) -> Option<(u16, u16, &'static str)> {
    let mut at = 2;
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    // Segments: FF, a kind, two bytes of length. The "start of frame" one has the measures.
    loop {
        let (kind, len) = (*data.get(at + 1)?, u16::from_be_bytes([*data.get(at + 2)?, *data.get(at + 3)?]) as usize);
        if *data.get(at)? != 0xFF || len < 2 {
            return None;
        }
        if matches!(kind, 0xC0..=0xC2) {
            let field = |n: usize| Some(u16::from_be_bytes([*data.get(at + n)?, *data.get(at + n + 1)?]));
            let space = match data.get(at + 9)? {
                1 => "DeviceGray",
                3 => "DeviceRGB",
                // shortcut: CMYK pictures from print shops are refused, convert them to RGB.
                _ => return None,
            };
            return Some((field(7)?, field(5)?, space)).filter(|(w, h, _)| *w > 0 && *h > 0);
        }
        at += 2 + len;
    }
}

/// Lays out marked-up lines (see the module's description) as a PDF file. `pictures` is the
/// folder the logo comes from.
pub fn render(markup: &str, pictures: Option<&std::path::Path>) -> Vec<u8> {
    let top = PAGE.1 - MARGIN;
    let mut logo: Option<(Vec<u8>, u16, u16, &str)> = None;
    let (mut pages, mut y) = (vec![String::new()], top);
    let show = |page: &mut String, x: f32, y: f32, size: f32, bold: bool, [r, g, b]: [f32; 3], text: &str| {
        let hex: String = text.chars().map(|c| format!("{:02X}", encode(c))).collect();
        *page += &format!("BT /F{} {size} Tf {r} {g} {b} rg {x:.2} {y:.2} Td <{hex}> Tj ET\n", if bold { 2 } else { 1 });
    };
    let (mut color, mut rule, mut title, mut text_size) = ([0.0; 3], [0.7; 3], 17.0, 10.0);
    for line in markup.lines() {
        let line = line.trim_end();
        if let Some(style) = line.strip_prefix("! ") {
            // Only plain numbers in a sensible range get into the file; anything else is ignored.
            let mut words = style.split_whitespace();
            let key = words.next().unwrap_or("");
            if key == "logo" {
                // One logo, a plain file name, at most a megabyte: it travels in every invoice mail.
                let (name, wide) = (words.next().unwrap_or(""), words.next().and_then(|w| w.parse::<f32>().ok()).unwrap_or(120.0));
                let plain = !name.starts_with('.') && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
                let data = pictures.filter(|_| plain && logo.is_none() && (10.0..=300.0).contains(&wide)).and_then(|dir| std::fs::read(dir.join(name)).ok());
                if let Some((data, (w, h, space))) = data.filter(|d| d.len() <= 1_000_000).and_then(|d| jpeg(&d).map(|m| (d, m))) {
                    let high = wide * h as f32 / w as f32;
                    let page = pages.last_mut().expect("has a page");
                    *page += &format!("q {wide:.2} 0 0 {high:.2} {:.2} {:.2} cm /Im1 Do Q\n", PAGE.0 - MARGIN - wide, y - high);
                    logo = Some((data, w, h, space));
                }
                continue;
            }
            let numbers: Vec<f32> = words.filter_map(|w| w.parse().ok()).filter(|n: &f32| (0.0..=40.0).contains(n)).collect();
            match (key, numbers.as_slice()) {
                ("color", &[r, g, b]) if r.max(g).max(b) <= 1.0 => color = [r, g, b],
                ("rule", &[r, g, b]) if r.max(g).max(b) <= 1.0 => rule = [r, g, b],
                ("title", &[size]) if size >= 6.0 => title = size,
                ("text", &[size]) if (6.0..=20.0).contains(&size) => text_size = size,
                _ => {}
            }
            continue;
        }
        if line == "---" {
            y -= 6.0;
            *pages.last_mut().expect("has a page") += &format!("{} {} {} RG 0.5 w {MARGIN} {y:.2} m {} {y:.2} l S\n", rule[0], rule[1], rule[2], PAGE.0 - MARGIN);
            y -= 4.0;
            continue;
        }
        if line == "_" {
            y -= 8.0;
            continue;
        }
        // A line marked "@ " is drawn as a QR code, each "|" in it standing for a line break.
        if let Some(Ok(code)) = line.strip_prefix("@ ").map(|text| qrcode::QrCode::new(text.replace('|', "\n"))) {
            // 90 pt (32 mm) wide: banking apps read that from paper without trouble.
            let (n, side) = (code.width(), 90.0);
            if y - side < MARGIN {
                pages.push(String::new());
                y = top;
            }
            y -= side;
            let unit = side / n as f32;
            let page = pages.last_mut().expect("has a page");
            *page += "0 g\n";
            for (i, _) in code.to_colors().iter().enumerate().filter(|(_, c)| **c == qrcode::Color::Dark) {
                // A hair larger than its place, so no light seams show between the squares.
                *page += &format!("{:.3} {:.3} {:.3} {:.3} re\n", MARGIN + (i % n) as f32 * unit, y + side - (i / n + 1) as f32 * unit, unit + 0.05, unit + 0.05);
            }
            *page += "f\n";
            continue;
        }
        let (size, bold, grey, indent, content) = match (line.get(..2), line.get(2..)) {
            (Some("# "), Some(text)) => (title, true, false, 0.0, text),
            (Some("* "), Some(text)) => (text_size, true, false, 0.0, text),
            (Some(". "), Some(text)) => (text_size, false, false, 0.0, text),
            (Some("~ "), Some(text)) => (text_size - 1.0, false, true, 0.0, text),
            (Some("- "), Some(text)) => (text_size, false, false, 12.0, text),
            // Blank lines and whatever the template's control lines leave behind.
            _ => continue,
        };
        let grey = if grey { [0.4; 3] } else { color };
        let (left, right) = content.rsplit_once('\t').unwrap_or((content, ""));
        let clean = |text: &str| text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>();
        let (left, right) = (clean(left), clean(right).trim().to_owned());
        let room = PAGE.0 - 2.0 * MARGIN - indent - if right.is_empty() { 0.0 } else { AMOUNT_COLUMN };
        // Bold letters are a little wider than the regular ones the widths are for.
        let rows = wrap(&left, if bold { size * 1.07 } else { size }, room);
        for (n, row) in rows.iter().enumerate() {
            let leading = size * 1.45;
            if y - leading < MARGIN {
                pages.push(String::new());
                y = top;
            }
            y -= leading;
            let page = pages.last_mut().expect("has a page");
            if n == 0 && indent > 0.0 {
                show(page, MARGIN + 2.0, y, size, false, grey, "•");
            }
            show(page, MARGIN + indent, y, size, bold, grey, row);
            if n == 0 && !right.is_empty() {
                // Amounts are as wide in bold as in regular; words in bold need a little more room.
                let wider = if bold && right.chars().any(char::is_alphabetic) { 1.07 } else { 1.0 };
                show(page, PAGE.0 - MARGIN - width(&right, size) * wider, y, size, bold, grey, &right);
            }
        }
        if size > text_size + 2.0 {
            y -= 6.0;
        }
    }

    // The file: catalog, page list, two fonts, then a page and its content per page, then the logo.
    let pictures = if logo.is_some() { format!(" /XObject << /Im1 {} 0 R >>", 5 + 2 * pages.len()) } else { String::new() };
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            (0..pages.len()).map(|n| format!("{} 0 R", 5 + 2 * n)).collect::<Vec<_>>().join(" "),
            pages.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding /WinAnsiEncoding >>".to_owned(),
    ];
    for (n, content) in pages.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] /Resources << /Font << /F1 3 0 R /F2 4 0 R >>{pictures} >> /Contents {} 0 R >>",
            PAGE.0,
            PAGE.1,
            6 + 2 * n
        ));
        // More than one page: each says at its foot which one it is and of which document (its
        // heading), so a missing or stray sheet is noticed.
        let number = format!("{} / {}", n + 1, pages.len());
        let title = markup.lines().find_map(|l| l.strip_prefix("# ")).unwrap_or("");
        let hex = |s: &str| s.chars().map(|c| format!("{:02X}", encode(c))).collect::<String>();
        let foot = format!(
            "BT /F1 8 Tf 0.4 g {MARGIN:.2} {y:.2} Td <{}> Tj ET\nBT /F1 8 Tf 0.4 g {:.2} {y:.2} Td <{}> Tj ET\n",
            hex(title),
            PAGE.0 - MARGIN - width(&number, 8.0),
            hex(&number),
            y = MARGIN / 2.0
        );
        let content = if pages.len() > 1 { format!("{content}{foot}") } else { content.clone() };
        objects.push(format!("<< /Length {} >>\nstream\n{content}endstream", content.len()));
    }
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![];
    for (n, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{object}\nendobj\n", n + 1).bytes());
    }
    if let Some((data, w, h, space)) = &logo {
        offsets.push(out.len());
        let head = format!("<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /{space} /BitsPerComponent 8 /Filter /DCTDecode /Length {} >>", data.len());
        out.extend(format!("{} 0 obj\n{head}\nstream\n", offsets.len()).bytes());
        out.extend(data);
        out.extend(b"\nendstream\nendobj\n");
    }
    let xref = out.len();
    let count = offsets.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", count + 1).bytes());
    for offset in offsets {
        out.extend(format!("{offset:010} 00000 n \n").bytes());
    }
    out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", count + 1).bytes());
    out
}

/// An invoice (or cancellation document) as a PDF in the given language: file name and content.
pub async fn invoice(app: &App, s: &Settings, invoice: &web::Invoice, lang: String) -> Result<(String, Vec<u8>)> {
    let doc = web::client::invoice_doc(app, s, invoice).await?;
    let template = app.template(s, "invoice.pdf.txt")?;
    let markup = i18n::sync_scope(lang, || template.render(doc))?;
    let name: String = invoice.number.chars().filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c)).collect();
    let pictures = crate::theme_dir(&s["theme"]).map(|dir| dir.join("static"));
    Ok((format!("{name}.pdf"), render(&markup, pictures.as_deref())))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cross-reference table has to point at each object, or readers refuse the file.
    #[test]
    fn file_structure_holds() {
        let long: String = (0..90).map(|n| format!("* Webspace {n} für example.org mit Umlauten äöüß\t{n},90 €\n- 25 GB\n")).collect();
        let pdf = render(&format!("# Rechnung RE-1\n. Köln\n---\n_\n{long}~ Ende\nno marker\n"), None);
        let text = String::from_utf8_lossy(&pdf).into_owned();
        assert!(text.starts_with("%PDF-1.4") && text.ends_with("%%EOF\n"));
        let xref: usize = text.rsplit("startxref\n").next().unwrap().lines().next().unwrap().parse().unwrap();
        assert!(text[xref..].starts_with("xref\n"));
        let offsets: Vec<usize> = text[xref..].lines().skip(3).take_while(|l| l.ends_with(" n ")).map(|l| l[..10].parse().unwrap()).collect();
        assert!(offsets.len() >= 8, "90 items need more than one page: {}", offsets.len());
        for (n, offset) in offsets.iter().enumerate() {
            assert!(text[*offset..].starts_with(&format!("{} 0 obj\n", n + 1)), "object {}", n + 1);
        }
        assert_eq!(text.matches("/Type /Page ").count(), (offsets.len() - 4) / 2);
        // "Köln" in the fonts' encoding, the euro sign at its WinAnsi place, and no stray text.
        assert!(text.contains("<4BF66C6E>") && text.contains("2C39302080>"), "{}", &text[..600]);
        assert!(!text.contains("no marker"));
    }

    #[test]
    fn a_theme_styles_the_document() {
        let text = |markup: &str| String::from_utf8_lossy(&render(markup, None)).into_owned();
        let plain = text("# A\n. b\n---\n");
        assert!(plain.contains("/F2 17 Tf 0 0 0 rg") && plain.contains("/F1 10 Tf 0 0 0 rg") && plain.contains("0.7 0.7 0.7 RG"));
        let styled = text("! color 0.1 0.2 0.4\n! rule 0 0.5 0\n! title 22\n! text 11\n# A\n. b\n~ c\n---\n");
        assert!(styled.contains("/F2 22 Tf 0.1 0.2 0.4 rg") && styled.contains("/F1 11 Tf 0.1 0.2 0.4 rg") && styled.contains("0 0.5 0 RG"));
        assert!(styled.contains("/F1 10 Tf 0.4 0.4 0.4 rg"), "small print stays grey, one point below the text");
        // Nothing but numbers in range gets into the file.
        assert_eq!(text("! color 2 0 0\n! color 1 0\n! title 900\n! text ) Tj ET\n! nonsense 1\n# A\n. b\n---\n"), plain);
    }

    #[test]
    fn a_theme_puts_its_logo_on_the_document() {
        // The smallest JPEG head there is: start, a frame of 200 x 100 in three colours.
        let picture = [&[0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, 0xC0, 0, 17, 8, 0, 100, 0, 200, 3][..], &[0; 9]].concat();
        assert_eq!(jpeg(&picture), Some((200, 100, "DeviceRGB")));
        assert_eq!((jpeg(b"GIF89a"), jpeg(&picture[..12]), jpeg(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0])), (None, None, None));
        let dir = std::env::temp_dir().join(format!("webnoobs-logo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("logo.jpg"), &picture).unwrap();
        std::fs::write(dir.join("note.jpg"), "no picture").unwrap();
        let text = |markup: &str| String::from_utf8_lossy(&render(markup, Some(&dir))).into_owned();
        let with = text("! logo logo.jpg 120\n# A\n. b\n");
        // 120 wide, so 60 high, its right edge at the margin and its top at the top margin.
        assert!(with.contains("q 120.00 0 0 60.00 419.00 726.00 cm /Im1 Do Q") && with.contains("/XObject << /Im1 7 0 R >>"), "{with}");
        assert!(with.contains("7 0 obj\n<< /Type /XObject /Subtype /Image /Width 200 /Height 100 /ColorSpace /DeviceRGB"));
        let xref: usize = with.rsplit("startxref\n").next().unwrap().lines().next().unwrap().parse().unwrap();
        // The offset counts bytes of the file, picture included.
        assert!(render("! logo logo.jpg 120\n# A\n. b\n", Some(&dir))[xref..].starts_with(b"xref\n0 8\n"));
        // No picture, a path out of the folder, a silly width: the document comes without.
        let plain = text("# A\n. b\n");
        for line in ["! logo note.jpg 120", "! logo ../logo.jpg 120", "! logo missing.jpg", "! logo logo.jpg 5000", "! logo"] {
            assert_eq!(text(&format!("{line}\n# A\n. b\n")), plain, "{line}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn amounts_end_at_the_right_margin() {
        assert!((width("1.234,56", 10.0) - (6.0 * 5.56 + 2.0 * 2.78)).abs() < 0.001);
        assert_eq!(wrap("aaa bbb ccc", 10.0, width("aaa bbb", 10.0)), ["aaa bbb", "ccc"]);
        // A word wider than the line is cut, also with letters of more than one byte, and nothing is lost.
        assert_eq!(wrap("aa bbbbb\u{e4}\u{e4} c", 10.0, width("bbb", 10.0)), ["aa", "bbb", "bb\u{e4}", "\u{e4} c"]);
        assert_eq!(wrap("abc", 10.0, 0.0), ["a", "b", "c"]);
    }
}
