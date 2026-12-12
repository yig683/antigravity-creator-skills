//! Keşif motoru v3 — metin normalleştirme, tür sınıflandırma, puanlama ve tekilleştirme.
//!
//! Bu modül ağ erişimi yapmaz; tamamı saf fonksiyonlardır ve birim testlerle korunur.
//! Tarama akışı (`scan.rs`) parçaları buradaki fonksiyonlarla süzer, puanlar ve birleştirir.
//!
//! Puan 0–100 arasıdır ve gerçekten dağılır:
//! * İvme           0–35  (günlük dinlenme, log ölçek: 50/gün → 0, 20K/gün → 35)
//! * Tür uyumu      0–30  (başlık 1.0, etiket/tür 0.7, açıklama 0.35 ağırlıklı kelime kanıtı)
//! * Popülerlik     0–10  (toplam dinlenme, log ölçek: 1K → 0, 1M → 10)
//! * Etkileşim      0–10  (Bayes yumuşatmalı beğeni ve repost oranı)
//! * Tazelik        0–10  (bugün 10 … 30 gün 2)
//! * Trend bonusu   0–5   (aynı şarkı birden çok hesaptan yüklenmişse)
//! * Referans kanal +6
//! * Cezalar: sınırda süre, "mix / set / lofi / snippet" gibi zayıf sinyaller.

use crate::sc::Track;

// ---------------------------------------------------------------------------
// Metin normalleştirme
// ---------------------------------------------------------------------------

/// Küçük büyük harf (small caps) karşılıkları: ᴀʙᴄ… → abc…
const SMALL_CAPS: &[(char, char)] = &[
    ('ᴀ', 'a'), ('ʙ', 'b'), ('ᴄ', 'c'), ('ᴅ', 'd'), ('ᴇ', 'e'), ('ꜰ', 'f'), ('ɢ', 'g'),
    ('ʜ', 'h'), ('ɪ', 'i'), ('ᴊ', 'j'), ('ᴋ', 'k'), ('ʟ', 'l'), ('ᴍ', 'm'), ('ɴ', 'n'),
    ('ᴏ', 'o'), ('ᴘ', 'p'), ('ʀ', 'r'), ('ꜱ', 's'), ('ᴛ', 't'), ('ᴜ', 'u'), ('ᴠ', 'v'),
    ('ᴡ', 'w'), ('ʏ', 'y'), ('ᴢ', 'z'),
];

fn fold_char(c: char) -> Option<char> {
    let u = c as u32;
    let mapped = match u {
        // Matematiksel alfanümerik harfler (𝐒𝐥𝐨𝐰𝐞𝐝, 𝘴𝘭𝘰𝘸𝘦𝘥 …): 52 harflik bloklar.
        0x1D400..=0x1D6A3 => {
            let off = (u - 0x1D400) % 52;
            Some(if off < 26 { (b'a' + off as u8) as char } else { (b'a' + (off - 26) as u8) as char })
        }
        // Matematiksel rakamlar (𝟏𝟐𝟑 …): 10'luk bloklar.
        0x1D7CE..=0x1D7FF => Some((b'0' + ((u - 0x1D7CE) % 10) as u8) as char),
        // Tam genişlik harf/rakam (ｓｌｏｗｅｄ).
        0xFF21..=0xFF3A => Some((b'a' + (u - 0xFF21) as u8) as char),
        0xFF41..=0xFF5A => Some((b'a' + (u - 0xFF41) as u8) as char),
        0xFF10..=0xFF19 => Some((b'0' + (u - 0xFF10) as u8) as char),
        // Daire içi harfler (ⓢⓛⓞⓦⓔⓓ / ⓈⓁⓄ).
        0x24B6..=0x24CF => Some((b'a' + (u - 0x24B6) as u8) as char),
        0x24D0..=0x24E9 => Some((b'a' + (u - 0x24D0) as u8) as char),
        _ => None,
    };
    if mapped.is_some() {
        return mapped;
    }
    if let Some((_, p)) = SMALL_CAPS.iter().find(|(s, _)| *s == c) {
        return Some(*p);
    }
    // Türkçe ve yaygın Latin aksanları → ASCII (anahtar eşleşmesi ve tekilleştirme için).
    Some(match c {
        'İ' | 'I' | 'ı' | 'í' | 'ì' | 'î' | 'ï' => 'i',
        'Ğ' | 'ğ' => 'g',
        'Ş' | 'ş' => 's',
        'Ç' | 'ç' => 'c',
        'Ö' | 'ö' | 'ó' | 'ò' | 'ô' | 'õ' => 'o',
        'Ü' | 'ü' | 'ú' | 'ù' | 'û' => 'u',
        'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
        'é' | 'è' | 'ê' | 'ë' => 'e',
        'ñ' => 'n',
        _ => return None,
    })
}

/// Süslü Unicode harfleri düz Latin'e çevirir, küçültür, harf/rakam dışını boşluğa çevirir
/// ve boşlukları tekler. Sonuç: yalnızca `[a-z0-9 ]` ve diğer dillerin harfleri.
pub fn fold_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_space = true;
    for c in s.chars() {
        // Birleştirici işaretler (ör. "İ".to_lowercase() içindeki nokta) atlanır.
        if ('\u{0300}'..='\u{036F}').contains(&c) {
            continue;
        }
        let folded: Vec<char> = match fold_char(c) {
            Some(p) => vec![p],
            None => c.to_lowercase().collect(),
        };
        for f in folded {
            if ('\u{0300}'..='\u{036F}').contains(&f) {
                continue;
            }
            if f.is_alphanumeric() {
                out.push(f);
                last_space = false;
            } else if !last_space {
                out.push(' ');
                last_space = true;
            }
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Normalleştirilmiş metinde kelime sınırlarına saygılı ifade araması.
/// `padded` = `" " + fold_text(..) + " "`; `phrase` zaten normalleştirilmiş olmalı.
fn has_phrase(padded: &str, phrase: &str) -> bool {
    let mut needle = String::with_capacity(phrase.len() + 2);
    needle.push(' ');
    needle.push_str(phrase);
    needle.push(' ');
    padded.contains(&needle)
}

fn pad(folded: &str) -> String {
    format!(" {folded} ")
}

// ---------------------------------------------------------------------------
// Tür sınıflandırma
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Genre {
    Hardtekk,
    Phonk,
    Slowed,
    SpedUp,
    /// Belirli bir tür yok ama TikTok / bass boosted / edit audio sinyali var.
    Edit,
}

impl Genre {
    pub fn label(self) -> &'static str {
        match self {
            Genre::Hardtekk => "Hardtekk",
            Genre::Phonk => "Phonk",
            Genre::Slowed => "Slowed + Reverb",
            Genre::SpedUp => "Sped Up",
            Genre::Edit => "Edit",
        }
    }
}

const SPECIFIC: [Genre; 4] = [Genre::Hardtekk, Genre::Phonk, Genre::Slowed, Genre::SpedUp];

/// Her türün kelime kanıtları (ağırlık 0–1). İfadeler `fold_text` biçimindedir.
fn terms(g: Genre) -> &'static [(&'static str, f32)] {
    match g {
        Genre::Hardtekk => &[
            ("hardtekk", 1.0), ("hardtek", 1.0), ("hard tekk", 1.0), ("tekk", 0.9), ("tekkno", 0.7),
            ("low honor", 0.8), ("schranz", 0.7), ("uptempo", 0.6), ("frenchcore", 0.6),
            ("jumpstyle", 0.7), ("hardstyle", 0.6), ("rawstyle", 0.5), ("hardtechno", 0.5),
            ("hard techno", 0.5),
        ],
        Genre::Phonk => &[
            ("phonk", 1.0), ("brazilian phonk", 1.0), ("drift phonk", 1.0), ("montagem", 0.9),
            ("krushfunk", 0.9), ("funk brasileiro", 0.8), ("brazilian funk", 0.8), ("funk mandelao", 0.8),
            ("mandelao", 0.7), ("automotivo", 0.8), ("funk automotivo", 0.9), ("bruxaria", 0.7),
            ("tralha", 0.5),
        ],
        Genre::Slowed => &[
            ("slowed", 1.0), ("slowed reverb", 1.0), ("super slowed", 1.0), ("ultra slowed", 1.0),
            ("extremely slowed", 1.0), ("slowed down", 1.0), ("reverb", 0.6), ("daycore", 0.6),
            ("pitched", 0.4),
        ],
        Genre::SpedUp => &[
            ("sped up", 1.0), ("spedup", 1.0), ("speed up", 0.9), ("speedup", 0.9), ("nightcore", 0.8),
            ("fast version", 0.5),
        ],
        Genre::Edit => &[
            ("bass boosted", 0.6), ("bassboosted", 0.6), ("tiktok", 0.5), ("tik tok", 0.5),
            ("edit audio", 0.7), ("audio edit", 0.6), ("edit", 0.4), ("viral", 0.3), ("best part", 0.4),
            ("trend", 0.3), ("trending", 0.3), ("loop", 0.2), ("remix", 0.15),
        ],
    }
}

/// Bir alanda (başlık/etiket/açıklama) türün kanıtı: eşleşen ifadelerin toplamı, en çok 1.
fn field_evidence(padded: &str, g: Genre, matched: &mut Vec<&'static str>) -> f32 {
    let mut sum = 0.0f32;
    for (p, w) in terms(g) {
        if has_phrase(padded, p) {
            sum += *w;
            if !matched.contains(p) {
                matched.push(p);
            }
        }
    }
    sum.min(1.0)
}

#[derive(Debug, Clone)]
pub struct GenreInfo {
    /// Baskın tür (hiç kanıt yoksa `None`).
    pub primary: Option<Genre>,
    /// Genel uyum 0..1.
    pub fit: f32,
    /// Tür başına kanıt 0..1 (SPECIFIC sırasıyla) + Edit.
    pub per_genre: [(Genre, f32); 5],
    pub matched: Vec<&'static str>,
}

impl GenreInfo {
    pub fn evidence(&self, g: Genre) -> f32 {
        self.per_genre.iter().find(|(x, _)| *x == g).map(|(_, v)| *v).unwrap_or(0.0)
    }

    pub fn label(&self) -> &'static str {
        self.primary.map(Genre::label).unwrap_or("")
    }
}

/// Parçanın türünü ve hedef türlere uyumunu çıkarır.
pub fn classify(t: &Track) -> GenreInfo {
    let title = pad(&fold_text(&t.title));
    let meta = pad(&fold_text(&format!("{} {}", t.tags, t.genre)));
    let desc = pad(&fold_text(&t.description));
    let mut matched = Vec::new();

    let all = [Genre::Hardtekk, Genre::Phonk, Genre::Slowed, Genre::SpedUp, Genre::Edit];
    let mut per = [(Genre::Hardtekk, 0.0f32); 5];
    for (i, g) in all.iter().enumerate() {
        let e = 1.0 * field_evidence(&title, *g, &mut matched)
            + 0.7 * field_evidence(&meta, *g, &mut matched)
            + 0.35 * field_evidence(&desc, *g, &mut matched);
        per[i] = (*g, e.min(1.0));
    }

    let mut spec: Vec<(Genre, f32)> = per.iter().copied().filter(|(g, _)| SPECIFIC.contains(g)).collect();
    spec.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let (best_g, best) = spec[0];
    let second = spec[1].1;
    let edit = per[4].1;

    let fit = (best + 0.15 * second + 0.35 * edit).min(1.0);
    // "MONTAGEM X (Slowed)" bir phonk parçasının slowed hali: tarz (Hardtekk/Phonk) etiketi,
    // hız değişikliği (Slowed/Sped Up) etiketinden önce gelir.
    let style = [Genre::Hardtekk, Genre::Phonk]
        .into_iter()
        .map(|g| (g, per.iter().find(|(x, _)| *x == g).map(|(_, v)| *v).unwrap_or(0.0)))
        .filter(|(_, v)| *v >= 0.6)
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    let primary = if let Some((g, _)) = style {
        Some(g)
    } else if best >= 0.3 {
        Some(best_g)
    } else if edit >= 0.3 || best > 0.0 {
        Some(if best > edit { best_g } else { Genre::Edit })
    } else {
        None
    };
    GenreInfo { primary, fit, per_genre: per, matched }
}

/// Tarama kaynağının hedef türleri (`None` = her hedef tür kabul).
pub fn target_genres(source: &str) -> Option<&'static [Genre]> {
    match source {
        "hardtekk" => Some(&[Genre::Hardtekk]),
        "phonk" => Some(&[Genre::Phonk]),
        "slowed_reverb" => Some(&[Genre::Slowed, Genre::SpedUp]),
        _ => None,
    }
}

/// Tür havuzu taramasında parça listeye alınabilir mi?
/// `all_viral`: herhangi bir hedef türde ya da güçlü edit sinyalinde kanıt olmalı.
pub fn passes_genre_gate(info: &GenreInfo, source: &str) -> bool {
    match target_genres(source) {
        Some(gs) => gs.iter().any(|g| info.evidence(*g) >= 0.3),
        None => info.fit >= 0.3,
    }
}

// ---------------------------------------------------------------------------
// Eleme kuralları
// ---------------------------------------------------------------------------

/// Kesin eleme: podcast, röportaj, saatlik döngüler, albüm, karaoke, eğitim, type beat.
pub fn hard_exclusion(t: &Track) -> Option<&'static str> {
    let title = fold_text(&t.title);
    let p = pad(&title);
    for (phrase, why) in [
        ("podcast", "podcast"),
        ("interview", "röportaj"),
        ("full album", "albüm"),
        ("karaoke", "karaoke"),
        ("tutorial", "eğitim"),
        ("type beat", "type beat"),
        ("lofi study", "lofi"),
    ] {
        if has_phrase(&p, phrase) {
            return Some(why);
        }
    }
    // "1 hour", "10 hours", "2 saat" …
    let toks: Vec<&str> = title.split(' ').collect();
    for w in toks.windows(2) {
        if w[0].chars().all(|c| c.is_ascii_digit()) && matches!(w[1], "hour" | "hours" | "hr" | "hrs" | "saat") {
            return Some("saatlik döngü");
        }
    }
    None
}

/// Parça tam haliyle indirilebilir mi? (`sc::stream_source` ile aynı kural.)
/// Transcoding bilgisi hiç gelmediyse (bazı uç noktalar `media` döndürmez) bilinmiyor sayılır
/// ve elenmez; indirme sırasında yeniden çözülür.
pub fn is_downloadable(t: &Track) -> bool {
    if t.blocked || !t.streamable || t.permalink_url.is_empty() {
        return false;
    }
    if !t.has_media {
        return true;
    }
    t.transcodings
        .iter()
        .any(|tc| !tc.snipped && (tc.protocol == "progressive" || tc.protocol == "hls"))
}

// ---------------------------------------------------------------------------
// Puanlama
// ---------------------------------------------------------------------------

/// Hesaplamada kullanılan en küçük yaş (gün): saatlik parçalarda ivme patlamasın.
const MIN_AGE_DAYS: f64 = 1.0;

pub fn per_day(views: i64, days: f64) -> f64 {
    views.max(0) as f64 / days.max(MIN_AGE_DAYS)
}

fn lerp01(x: f64, lo: f64, hi: f64) -> f64 {
    ((x - lo) / (hi - lo)).clamp(0.0, 1.0)
}

/// Bayes yumuşatmalı oran: az dinlenmiş parçada tek tük beğeni oranı şişirmesin.
fn smoothed_rate(hits: i64, plays: i64, prior_rate: f64, prior_plays: f64) -> f64 {
    (hits.max(0) as f64 + prior_rate * prior_plays) / (plays.max(0) as f64 + prior_plays)
}

pub fn fmt_k(n: f64) -> String {
    if n >= 1_000_000.0 {
        format!("{:.1}M", n / 1_000_000.0)
    } else if n >= 10_000.0 {
        format!("{:.0}K", n / 1000.0)
    } else if n >= 1_000.0 {
        format!("{:.1}K", n / 1000.0)
    } else {
        format!("{:.0}", n)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScoreCtx {
    /// Parçanın yaşı (gün).
    pub days: f64,
    /// Aynı şarkıyı yükleyen farklı hesap sayısı (en az 1).
    pub uploads: u32,
    /// Referans kanal listesinden mi geldi?
    pub reference: bool,
    /// Kullanıcının bizzat seçtiği kaynak (beğeniler / özel link / referans kanal):
    /// tür kanıtı zayıf olsa da tür puanı tabanı verilir.
    pub trusted_source: bool,
}

#[derive(Debug, Clone)]
pub struct Score {
    pub total: i32,
    pub reasons: Vec<String>,
    pub per_day: f64,
}

pub fn score_track(t: &Track, g: &GenreInfo, ctx: &ScoreCtx) -> Score {
    let mut reasons: Vec<String> = Vec::new();
    let mut total = 0.0f64;

    // 1) Tür uyumu (0–30)
    let fit = if ctx.trusted_source { g.fit.max(0.4) } else { g.fit } as f64;
    total += 30.0 * fit;
    if let Some(p) = g.primary {
        reasons.push(p.label().to_string());
    }

    // 2) İvme (0–35)
    let pd = per_day(t.views, ctx.days);
    let momentum = 35.0 * lerp01(pd.max(1.0).log10(), 50f64.log10(), 20_000f64.log10());
    total += momentum;
    if pd >= 100.0 {
        reasons.push(format!("{}/gün", fmt_k(pd)));
    }

    // 3) Popülerlik (0–10)
    total += 10.0 * lerp01((t.views.max(1) as f64).log10(), 3.0, 6.0);

    // 4) Etkileşim (0–10)
    let like_rate = smoothed_rate(t.likes, t.views, 0.02, 5_000.0);
    let repost_rate = smoothed_rate(t.reposts, t.views, 0.002, 5_000.0);
    total += 7.0 * lerp01(like_rate, 0.01, 0.05) + 3.0 * lerp01(repost_rate, 0.001, 0.008);
    if like_rate >= 0.035 && t.views >= 1_000 {
        reasons.push(format!("%{:.1} beğeni", t.likes as f64 / t.views.max(1) as f64 * 100.0));
    }

    // 5) Tazelik (0–10)
    let d = ctx.days;
    let fresh = if d <= 1.0 { 10.0 } else if d <= 3.0 { 8.0 } else if d <= 7.0 { 6.0 } else if d <= 14.0 { 4.0 } else if d <= 30.0 { 2.0 } else { 0.0 };
    total += fresh;
    if d <= 3.0 {
        reasons.push(if d < 1.0 { "Taze (bugün)".to_string() } else { format!("Taze ({} gün)", d.round() as i64) });
    }

    // 6) Trend: aynı şarkı birden çok hesapta
    if ctx.uploads >= 2 {
        total += (2.0 * ctx.uploads as f64 - 1.0).min(5.0);
        reasons.push(format!("{} farklı yükleme", ctx.uploads));
    }

    // 7) Referans kanal
    if ctx.reference {
        total += 6.0;
        reasons.push("Referans kanal".into());
    }

    // 8) Cezalar
    let dur = t.duration_secs;
    if dur > 0.0 && dur < 45.0 {
        total -= 8.0;
        reasons.push("Kısa".into());
    } else if dur > 360.0 {
        total -= 8.0;
        reasons.push("Uzun".into());
    }
    let title = pad(&fold_text(&t.title));
    for (phrase, pen) in [("mix", 12.0), ("dj set", 15.0), ("live set", 15.0), ("mixtape", 12.0), ("lofi", 8.0), ("snippet", 8.0), ("preview", 8.0)] {
        if has_phrase(&title, phrase) {
            total -= pen;
            reasons.push(format!("Zayıf: {phrase}"));
            break;
        }
    }

    Score { total: total.round().clamp(0.0, 100.0) as i32, reasons, per_day: pd }
}

// ---------------------------------------------------------------------------
// Tekilleştirme
// ---------------------------------------------------------------------------

/// Tekilleştirmede atılan edit/tür sözcükleri (şarkının kendisini tanımlamazlar).
const EDIT_WORDS: &[&str] = &[
    "slowed", "reverb", "super", "ultra", "extremely", "sped up", "speed up", "spedup", "speedup",
    "slowed down", "bass boosted", "bassboosted", "boosted", "tiktok", "tik tok", "edit", "audio",
    "remix", "version", "ver", "official", "visualizer", "lyrics", "lyric", "video", "nightcore",
    "daycore", "phonk", "hardtekk", "hardtek", "tekk", "viral", "trend", "trending", "best part",
    "loop", "pitched", "8d", "remake", "free download", "free dl", "y2mate com", "320kbps", "kbps",
    "mp3", "hq", "hd", "extended", "perfect", "part", "pt",
];

fn strip_brackets(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0i32;
    for c in s.chars() {
        match c {
            '(' | '[' | '{' | '【' | '「' => depth += 1,
            ')' | ']' | '}' | '】' | '」' => depth = (depth - 1).max(0),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

fn clean_segment(seg: &str) -> String {
    let mut p = pad(&fold_text(seg));
    // "feat. X", "ft X", "prod. X" ve sonrası atılır.
    for cut in [" feat ", " ft ", " featuring ", " prod "] {
        if let Some(i) = p.find(cut) {
            p.truncate(i + 1);
        }
    }
    // Uzun ifadeler önce silinsin.
    let mut words: Vec<&str> = EDIT_WORDS.to_vec();
    words.sort_by_key(|w| std::cmp::Reverse(w.len()));
    for w in words {
        let needle = format!(" {w} ");
        while p.contains(&needle) {
            p = p.replace(&needle, " ");
        }
    }
    p.split(' ')
        .filter(|tok| !tok.is_empty())
        // Yıl etiketleri (2019–2029)
        .filter(|tok| !(tok.len() == 4 && (tok.starts_with("201") || tok.starts_with("202")) && tok.chars().all(|c| c.is_ascii_digit())))
        .collect::<Vec<_>>()
        .join("")
}

/// Aynı şarkının farklı yüklemelerini birleştirmek için anahtar.
/// "Sanatçı - Şarkı (Slowed)" ve "ŞARKI [super slowed]" aynı anahtara düşer.
pub fn core_key(title: &str) -> String {
    let base = strip_brackets(title);
    let segments: Vec<String> = base
        .split(|c| c == '|' || c == '/' || c == '–' || c == '—')
        .flat_map(|s| s.split(" - ").map(str::to_string).collect::<Vec<_>>())
        .map(|s| clean_segment(&s))
        .filter(|s| !s.is_empty())
        .collect();
    // "Sanatçı - Şarkı" biçiminde şarkı adı genelde son anlamlı parçadır.
    if let Some(last) = segments.iter().rev().find(|s| s.chars().count() >= 3) {
        return last.clone();
    }
    if let Some(any) = segments.last() {
        return any.clone();
    }
    fold_text(title).replace(' ', "")
}

/// Bir yükleyici adı referans kanal adlarından biriyle eşleşiyor mu?
pub fn is_reference_uploader(uploader: &str, reference_names: &[String]) -> bool {
    let u = fold_text(uploader).replace(' ', "");
    !u.is_empty()
        && reference_names
            .iter()
            .map(|n| fold_text(n).replace(' ', ""))
            .any(|n| !n.is_empty() && (u == n || u.contains(&n)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sc::Transcoding;

    pub fn track(title: &str) -> Track {
        Track {
            id: "1".into(),
            title: title.into(),
            uploader: "u".into(),
            permalink_url: "https://soundcloud.com/u/t".into(),
            duration_secs: 140.0,
            views: 50_000,
            likes: 1_500,
            reposts: 40,
            artwork_url: None,
            created_at: None,
            description: String::new(),
            genre: String::new(),
            tags: String::new(),
            streamable: true,
            blocked: false,
            transcodings: Vec::new(),
            has_media: false,
            track_authorization: String::new(),
        }
    }

    fn ctx(days: f64) -> ScoreCtx {
        ScoreCtx { days, uploads: 1, ..Default::default() }
    }

    #[test]
    fn fold_handles_fancy_and_turkish_text() {
        assert_eq!(fold_text("𝐒𝐥𝐨𝐰𝐞𝐝 + 𝘙𝘦𝘷𝘦𝘳𝘣"), "slowed reverb");
        assert_eq!(fold_text("ｓｌｏｗｅｄ"), "slowed");
        assert_eq!(fold_text("ꜱʟᴏᴡᴇᴅ"), "slowed");
        assert_eq!(fold_text("ARDA DOĞAN İŞÇİ"), "arda dogan isci");
        assert_eq!(fold_text("  🔥SLOWED+REVERB🔥  "), "slowed reverb");
    }

    #[test]
    fn phrase_matching_respects_word_boundaries() {
        let p = pad(&fold_text("Deluxe Edition - Funky Credits"));
        assert!(!has_phrase(&p, "edit"));
        assert!(!has_phrase(&p, "funk"));
        assert!(has_phrase(&pad(&fold_text("song (edit audio)")), "edit audio"));
        assert!(has_phrase(&pad(&fold_text("SPED-UP")), "sped up"));
        assert!(!has_phrase(&pad(&fold_text("remix")), "mix"));
    }

    #[test]
    fn classifies_genres() {
        assert_eq!(classify(&track("SOMETIMES HARDTEKK (Slowed)")).primary, Some(Genre::Hardtekk));
        assert_eq!(classify(&track("MONTAGEM CORAL - Brazilian Phonk")).primary, Some(Genre::Phonk));
        assert_eq!(classify(&track("MONTAGEM VANDELA (Super Slowed)")).primary, Some(Genre::Phonk));
        assert_eq!(classify(&track("Die For You (super slowed + reverb)")).primary, Some(Genre::Slowed));
        assert_eq!(classify(&track("Blinding Lights (sped up)")).primary, Some(Genre::SpedUp));
        assert_eq!(classify(&track("random song bass boosted tiktok")).primary, Some(Genre::Edit));
        let pop = classify(&track("Taylor Swift - Shake It Off"));
        assert_eq!(pop.primary, None);
        assert!(!passes_genre_gate(&pop, "all_viral"));
        // Etiketten gelen kanıt da sayılır.
        let mut t = track("Gece Yarısı");
        t.tags = "hardtekk tekk".into();
        assert!(passes_genre_gate(&classify(&t), "hardtekk"));
        // Phonk parçası hardtekk havuzuna girmez.
        assert!(!passes_genre_gate(&classify(&track("Drift Phonk 2026")), "hardtekk"));
    }

    #[test]
    fn hard_exclusions() {
        assert!(hard_exclusion(&track("Phonk Podcast #12")).is_some());
        assert!(hard_exclusion(&track("slowed reverb 1 hour loop")).is_some());
        assert!(hard_exclusion(&track("Hardtekk type beat")).is_some());
        assert!(hard_exclusion(&track("Hourglass (slowed)")).is_none());
    }

    #[test]
    fn downloadability_gate() {
        let mut t = track("x");
        assert!(is_downloadable(&t), "media bilgisi yoksa elenmez");
        t.has_media = true;
        assert!(!is_downloadable(&t), "media var ama transcoding yok");
        let tc = |protocol: &str, snipped: bool| Transcoding {
            url: "u".into(),
            preset: String::new(),
            protocol: protocol.into(),
            mime: String::new(),
            snipped,
        };
        t.transcodings = vec![tc("ctr-encrypted-hls", false), tc("cbc-encrypted-hls", false)];
        assert!(!is_downloadable(&t), "yalnızca DRM");
        t.transcodings = vec![tc("hls", true)];
        assert!(!is_downloadable(&t), "yalnızca önizleme");
        t.transcodings = vec![tc("ctr-encrypted-hls", false), tc("hls", false)];
        assert!(is_downloadable(&t));
        t.blocked = true;
        assert!(!is_downloadable(&t));
    }

    #[test]
    fn score_spreads_and_rewards_momentum() {
        let g = classify(&track("SOMETIMES HARDTEKK (Slowed)"));
        let mut hot = track("SOMETIMES HARDTEKK (Slowed)");
        hot.views = 400_000;
        hot.likes = 18_000;
        let mut cold = hot.clone();
        cold.views = 400_000;
        let s_hot = score_track(&hot, &g, &ctx(3.0));
        let s_cold = score_track(&cold, &g, &ctx(200.0));
        assert!(s_hot.total > s_cold.total + 15, "{} vs {}", s_hot.total, s_cold.total);
        assert!(s_hot.total >= 85, "gerçek viral parça zirve puan almalı: {}", s_hot.total);

        let mut weak = track("random song");
        weak.views = 800;
        weak.likes = 3;
        let s_weak = score_track(&weak, &classify(&weak), &ctx(20.0));
        assert!(s_weak.total < 25, "alakasız ve az dinlenen: {}", s_weak.total);
    }

    #[test]
    fn engagement_is_smoothed() {
        let g = classify(&track("hardtekk"));
        let mut tiny = track("hardtekk");
        tiny.views = 20;
        tiny.likes = 15; // %75 ama 20 dinlenme
        tiny.reposts = 10;
        let mut solid = track("hardtekk");
        solid.views = 20;
        solid.likes = 0;
        solid.reposts = 0;
        let d = score_track(&tiny, &g, &ctx(5.0)).total - score_track(&solid, &g, &ctx(5.0)).total;
        assert!(d <= 2, "az örneklemli oran puanı şişirmemeli: {d}");
    }

    #[test]
    fn trend_bonus_for_multiple_uploads() {
        let t = track("MONTAGEM XONADA (slowed)");
        let g = classify(&t);
        let one = score_track(&t, &g, &ScoreCtx { days: 5.0, uploads: 1, ..Default::default() }).total;
        let three = score_track(&t, &g, &ScoreCtx { days: 5.0, uploads: 3, ..Default::default() }).total;
        assert_eq!(three - one, 5);
    }

    #[test]
    fn core_key_merges_reuploads() {
        let a = core_key("SOMETIMES (HARDTEKK) [Super Slowed]");
        let b = core_key("Sometimes Hardtekk - slowed + reverb");
        let c = core_key("𝐒𝐎𝐌𝐄𝐓𝐈𝐌𝐄𝐒 - HARDTEKK EDIT 2026");
        assert_eq!(a, "sometimes");
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(core_key("DJ X - Montagem Coral (Sped Up)"), core_key("MONTAGEM CORAL slowed"));
        assert_ne!(core_key("Montagem Coral"), core_key("Montagem Xonada"));
        assert_eq!(core_key("Song Name feat. Someone (slowed)"), core_key("song name"));
    }

    #[test]
    fn reference_uploader_matching() {
        let refs = vec!["arda doğan".to_string(), "low honor".to_string()];
        assert!(is_reference_uploader("Arda Dogan", &refs));
        assert!(is_reference_uploader("LOW HONOR edits", &refs));
        assert!(!is_reference_uploader("random", &refs));
    }
}
