//! Keşif motoru v3 — "Keşfet & Puanla" taraması.
//!
//! Akış:
//! 1. **Ana tarama** — kaynağa göre az sayıda ama isabetli istek: tür etiketi aramaları
//!    (`filter.genre_or_tag`, seçilen tarih süzgeciyle) + türe özel birkaç anahtar kelime araması.
//! 2. **Benzer parçalar** — ilk turda en hızlı yükselen parçaların SoundCloud öneri listeleri
//!    (aynı akımın yeni yüklemelerini yakalamanın en iyi yolu).
//! 3. **Genişletme** (isteğe bağlı) — aralıkta yeterli parça yoksa son 1 yıl + ikinci öneri turu.
//!
//! Her parça kapılardan geçer: tarih aralığı, süre, indirilebilirlik (DRM / önizleme),
//! kesin elemeler (podcast, saatlik döngü …) ve tür uyumu. Ardından aynı şarkının farklı
//! yüklemeleri tek kayda birleştirilir, arşivde olanlar ve daha önce gösterilenler ayrılır,
//! puanlanır ve kademeli sıralanır. Daha önce gösterilen parçalar yalnızca liste başka türlü
//! dolmuyorsa ve açıkça işaretlenerek geri gelir.
//!
//! Ağ + puanlama çekirdeği (`discover`) `AppState` olmadan da çalışır
//! (bkz. `examples/discover_probe.rs`).

use crate::sc::{ScClient, Track};
use crate::score::{
    classify, core_key, fmt_k, fold_text, hard_exclusion, is_downloadable, is_reference_uploader,
    passes_genre_gate, score_track, target_genres, GenreInfo, ScoreCtx,
};
use crate::state::{save_seen, AppState, Candidate};
use anyhow::Result;
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

// ---------------------------------------------------------------------------
// Kaynak tanımları
// ---------------------------------------------------------------------------

struct Pool {
    key: &'static str,
    /// `filter.genre_or_tag` ile aranacak etiketler (sayfa 0/50/100).
    tags: &'static [&'static str],
    /// Türe özel anahtar kelime aramaları.
    queries: &'static [&'static str],
    /// Anahtar kelime aramalarında taranacak sayfalar.
    query_offsets: &'static [usize],
}

const POOLS: &[Pool] = &[
    Pool {
        key: "hardtekk",
        tags: &["hardtekk", "tekk"],
        queries: &["hardtekk slowed", "hardtekk edit", "hardtekk bass boosted", "tekk remix"],
        query_offsets: &[0, 50],
    },
    Pool {
        key: "phonk",
        tags: &["phonk", "montagem"],
        queries: &["brazilian phonk", "montagem slowed", "phonk edit", "funk automotivo"],
        query_offsets: &[0, 50],
    },
    Pool {
        key: "slowed_reverb",
        tags: &["slowed", "sped up"],
        queries: &["slowed reverb", "super slowed", "sped up tiktok", "slowed edit audio"],
        query_offsets: &[0, 50],
    },
    Pool {
        key: "all_viral",
        tags: &["hardtekk", "phonk", "slowed"],
        queries: &[
            "hardtekk slowed",
            "brazilian phonk",
            "super slowed",
            "sped up tiktok",
            "tiktok edit audio",
            "montagem",
        ],
        query_offsets: &[0],
    },
];

const TAG_OFFSETS: &[usize] = &[0, 50, 100];
/// Öneri listesi taranacak tohum parça sayısı (tur başına).
const RELATED_SEEDS: usize = 6;
/// Genişletilmiş aralık: seçilen aralığın 4 katı, en az 30 en çok 90 gün.
/// (Çok eski hit'ler yeniden yükleme için doymuştur; amaç yükselen parçaları bulmak.)
pub fn expanded_window(max_days: f64) -> f64 {
    if max_days <= 0.0 {
        0.0
    } else {
        (max_days * 4.0).clamp(30.0, 90.0).max(max_days)
    }
}
const CONCURRENCY: usize = 6;

/// Referans kanalların görünen adları: başka kaynaklardan gelse de bonus alırlar.
pub const REFERENCE_NAMES: &[&str] = &[
    "phonkinho", "arda doğan", "big chunk", "bora", "low honor", "me0o0", "kewzy", "d3n_z",
    "userkyuv", "reverox", "jigsawdaemon",
];

fn pool(source: &str) -> Option<&'static Pool> {
    POOLS.iter().find(|p| p.key == source)
}

// ---------------------------------------------------------------------------
// Tarih / biçim yardımcıları
// ---------------------------------------------------------------------------

/// SoundCloud'un `filter.created_at` değerini gün sayısından seçer.
pub fn created_filter(max_days: f64) -> Option<&'static str> {
    if max_days <= 0.0 {
        None
    } else if max_days <= 1.0 {
        Some("last_day")
    } else if max_days <= 7.0 {
        Some("last_week")
    } else if max_days <= 30.0 {
        Some("last_month")
    } else {
        Some("last_year")
    }
}

pub fn days_since(created_at: Option<&str>, now: DateTime<Utc>) -> Option<f64> {
    let parsed = DateTime::parse_from_rfc3339(created_at?).ok()?;
    Some((now - parsed.with_timezone(&Utc)).num_seconds() as f64 / 86_400.0)
}

pub fn format_relative_time(created_at: Option<&str>, now: DateTime<Utc>) -> String {
    let Some(days) = days_since(created_at, now) else {
        return "Yeni".into();
    };
    if days < 0.0 {
        return "Yeni".into();
    }
    if days < 1.0 {
        let hours = ((days * 24.0) as i64).max(1);
        return format!("{}s önce", hours);
    }
    format!("{}g önce", days as i64)
}

pub fn format_duration(seconds: f64) -> String {
    if seconds <= 0.0 {
        return "—".into();
    }
    let total = seconds as i64;
    format!("{}:{:02}", total / 60, total % 60)
}

/// Parça aday havuzuna girebilir mi (tarih + süre)? Girerse yaşını (gün) döner.
/// `window_days <= 0` ise tarih sınırı yoktur.
pub fn accept_age(t: &Track, now: DateTime<Utc>, window_days: f64) -> Option<f64> {
    let days = match days_since(t.created_at.as_deref(), now) {
        Some(d) => d.max(0.0),
        None if window_days <= 0.0 => 30.0,
        None => return None,
    };
    if window_days > 0.0 && days > window_days {
        return None;
    }
    if t.duration_secs > 0.0 && (t.duration_secs < 30.0 || t.duration_secs > 600.0) {
        return None;
    }
    Some(days)
}

// ---------------------------------------------------------------------------
// Çekirdeğin girdi / çıktıları
// ---------------------------------------------------------------------------

/// `ScClient`'e erişim (uygulama durumu ya da yalın istemci).
pub trait ScSource: Send + Sync + 'static {
    fn sc(&self) -> &ScClient;
}

impl ScSource for AppState {
    fn sc(&self) -> &ScClient {
        &self.sc
    }
}

impl ScSource for ScClient {
    fn sc(&self) -> &ScClient {
        self
    }
}

#[derive(Debug, Clone)]
pub struct ScanParams {
    pub source: String,
    pub custom_input: String,
    pub min_score: i32,
    pub target_count: usize,
    pub max_days: f64,
    pub min_views: i64,
    pub expand: bool,
    /// "Beğenilerim" için hesap kimliği (giriş yapılmışsa).
    pub likes_user: Option<String>,
    /// Referans kanal linkleri.
    pub channels: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Exclusions {
    /// Daha önce gösterilen parça adresleri.
    pub seen: HashSet<String>,
    /// Arşivdeki şarkıların `core_key` değerleri.
    pub archive_keys: HashSet<String>,
}

/// İlerleme bildirimi ve iptal. Uygulamada `AppState`'e yazar; örnekte konsola.
pub struct Reporter {
    state: Option<Arc<AppState>>,
    local_cancel: AtomicBool,
    verbose: bool,
}

impl Reporter {
    pub fn for_app(state: Arc<AppState>) -> Self {
        Self { state: Some(state), local_cancel: AtomicBool::new(false), verbose: false }
    }

    pub fn console(verbose: bool) -> Self {
        Self { state: None, local_cancel: AtomicBool::new(false), verbose }
    }

    fn cancelled(&self) -> bool {
        match &self.state {
            Some(s) => s.cancel_scan.load(Ordering::SeqCst),
            None => self.local_cancel.load(Ordering::SeqCst),
        }
    }

    async fn progress(&self, progress: f32, stage: String, done: usize, total: usize) {
        match &self.state {
            Some(s) => {
                let mut c = s.curator.write().await;
                c.progress = progress;
                c.stage = stage;
                c.batch_index = done;
                c.batch_total = total;
            }
            None if self.verbose => eprintln!("[{:>3.0}%] {}", progress * 100.0, stage),
            None => {}
        }
    }

    async fn log(&self, msg: String) {
        match &self.state {
            Some(s) => s.curator.write().await.log = msg,
            None if self.verbose => eprintln!("· {msg}"),
            None => {}
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScanStats {
    pub requests: usize,
    pub errors: usize,
    /// Kapılardan geçip havuza alınan farklı parça adresi.
    pub accepted: usize,
    pub undownloadable: usize,
    pub excluded: usize,
    pub off_genre: usize,
    /// Birleştirilen tekrar yüklemeler.
    pub merged: usize,
    pub in_archive: usize,
    pub seen_refill: usize,
    pub expanded: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub candidates: Vec<Candidate>,
    pub summary: String,
    pub cancelled: bool,
    pub stats: ScanStats,
}

// ---------------------------------------------------------------------------
// İstekler
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Fetch {
    Search { q: String, filter: Option<&'static str>, offset: usize },
    Tag { tag: String, filter: Option<&'static str>, offset: usize },
    Related { id: String },
    Url { url: String, pages: usize },
    Likes { user: String },
}

#[derive(Debug, Clone)]
struct Job {
    fetch: Fetch,
    /// Referans kanal listesinden gelen iş.
    curated: bool,
}

/// Kaynağa göre ana tarama işleri.
fn primary_jobs(p: &ScanParams) -> Vec<Job> {
    let filter = created_filter(p.max_days);
    let mut jobs = Vec::new();
    let custom = p.custom_input.trim();
    match p.source.as_str() {
        "curated_creators" => {
            for url in &p.channels {
                jobs.push(Job { fetch: Fetch::Url { url: url.clone(), pages: 2 }, curated: true });
            }
        }
        "my_likes" => {
            if let Some(u) = &p.likes_user {
                jobs.push(Job { fetch: Fetch::Likes { user: u.clone() }, curated: false });
            } else if !custom.is_empty() {
                let profile = custom
                    .split(['?', '#'])
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .trim_end_matches("/likes")
                    .to_string();
                jobs.push(Job { fetch: Fetch::Url { url: format!("{profile}/likes"), pages: 1 }, curated: false });
            }
        }
        "custom_url" if custom.starts_with("http") => {
            jobs.push(Job { fetch: Fetch::Url { url: custom.to_string(), pages: 2 }, curated: false });
        }
        "custom_url" => {
            if !custom.is_empty() {
                for offset in [0, 50, 100] {
                    jobs.push(Job { fetch: Fetch::Search { q: custom.to_string(), filter, offset }, curated: false });
                }
                if !custom.contains(' ') {
                    for offset in [0, 50] {
                        jobs.push(Job { fetch: Fetch::Tag { tag: custom.to_lowercase(), filter, offset }, curated: false });
                    }
                }
            }
        }
        other => {
            let pl = pool(other).unwrap_or(&POOLS[3]);
            for tag in pl.tags {
                for &offset in TAG_OFFSETS {
                    jobs.push(Job { fetch: Fetch::Tag { tag: (*tag).into(), filter, offset }, curated: false });
                }
            }
            for q in pl.queries {
                for &offset in pl.query_offsets {
                    jobs.push(Job { fetch: Fetch::Search { q: (*q).into(), filter, offset }, curated: false });
                }
            }
        }
    }
    jobs
}

/// Genişletme işleri: genişletilmiş aralığın etiket aramaları.
fn expansion_jobs(p: &ScanParams) -> Vec<Job> {
    let Some(pl) = pool(&p.source) else { return Vec::new() };
    let window = expanded_window(p.max_days);
    let filter = created_filter(window);
    if window <= p.max_days || filter == created_filter(p.max_days) {
        // Aynı süzgeç zaten ana taramada kullanıldı; yalnızca öneri turu yeterli.
        return Vec::new();
    }
    let mut jobs = Vec::new();
    for tag in pl.tags {
        for offset in [0, 50] {
            jobs.push(Job { fetch: Fetch::Tag { tag: (*tag).into(), filter, offset }, curated: false });
        }
    }
    jobs
}

/// Arama tabanlı kaynaklar "benzer parçalar" ve genişletme turlarından yararlanır.
fn is_search_source(p: &ScanParams) -> bool {
    pool(&p.source).is_some() || (p.source == "custom_url" && !p.custom_input.trim().starts_with("http"))
}

type TaskResult = (bool, Result<Vec<Track>, String>);

fn spawn_job<S: ScSource>(set: &mut JoinSet<TaskResult>, src: &Arc<S>, sem: &Arc<Semaphore>, job: Job) {
    let src = Arc::clone(src);
    let sem = Arc::clone(sem);
    set.spawn(async move {
        let _permit = sem.acquire().await.ok();
        let sc = src.sc();
        let res = match &job.fetch {
            Fetch::Search { q, filter, offset } => sc.search(q, *filter, *offset).await,
            Fetch::Tag { tag, filter, offset } => sc.search_tag(tag, *filter, *offset).await,
            Fetch::Related { id } => sc.related(id, 50).await,
            Fetch::Url { url, pages } => sc.tracks_from_url_pages(url, *pages).await,
            Fetch::Likes { user } => sc.user_likes(user, 50).await,
        };
        (job.curated, res.map_err(|e| e.to_string()))
    });
}

// ---------------------------------------------------------------------------
// Havuz
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Entry {
    track: Track,
    curated: bool,
    reference: bool,
    days: f64,
    genre: GenreInfo,
}

struct PoolState<'a> {
    p: &'a ScanParams,
    now: DateTime<Utc>,
    window_days: f64,
    reference_names: Vec<String>,
    entries: HashMap<String, Entry>,
    rejected: HashSet<String>,
    stats: ScanStats,
}

impl<'a> PoolState<'a> {
    fn new(p: &'a ScanParams, now: DateTime<Utc>) -> Self {
        let window_days = if p.max_days <= 0.0 {
            0.0
        } else if p.expand && is_search_source(p) {
            expanded_window(p.max_days)
        } else {
            p.max_days
        };
        Self {
            p,
            now,
            window_days,
            reference_names: REFERENCE_NAMES.iter().map(|s| s.to_string()).collect(),
            entries: HashMap::new(),
            rejected: HashSet::new(),
            stats: ScanStats::default(),
        }
    }

    fn in_window(&self, days: f64) -> bool {
        self.p.max_days <= 0.0 || days <= self.p.max_days
    }

    /// Bir parçayı kapılardan geçirip havuza ekler.
    fn ingest(&mut self, t: Track, curated: bool) {
        let url = t.permalink_url.clone();
        if url.is_empty() || self.entries.contains_key(&url) || self.rejected.contains(&url) {
            return;
        }
        let Some(days) = accept_age(&t, self.now, self.window_days) else {
            return;
        };
        if !is_downloadable(&t) {
            self.stats.undownloadable += 1;
            self.rejected.insert(url);
            return;
        }
        if hard_exclusion(&t).is_some() {
            self.stats.excluded += 1;
            self.rejected.insert(url);
            return;
        }
        let genre = classify(&t);
        let reference = curated || is_reference_uploader(&t.uploader, &self.reference_names);
        let gated = target_genres(&self.p.source).is_some() || self.p.source == "all_viral";
        if gated && !reference && !passes_genre_gate(&genre, &self.p.source) {
            self.stats.off_genre += 1;
            self.rejected.insert(url);
            return;
        }
        self.entries.insert(url, Entry { track: t, curated, reference, days, genre });
    }

    fn trusted(&self) -> bool {
        matches!(self.p.source.as_str(), "curated_creators" | "my_likes" | "custom_url")
    }

    fn base_score(&self, e: &Entry, uploads: u32) -> crate::score::Score {
        score_track(
            &e.track,
            &e.genre,
            &ScoreCtx { days: e.days, uploads, reference: e.reference, trusted_source: self.trusted() || e.curated },
        )
    }

    /// Öneri listesi için tohumlar: aralık içindeki en hızlı yükselen parçalar.
    fn seeds(&self, used: &HashSet<String>, n: usize, any_window: bool) -> Vec<String> {
        let mut v: Vec<(&Entry, f64)> = self
            .entries
            .values()
            .filter(|e| !e.track.id.is_empty() && !used.contains(&e.track.id))
            .filter(|e| any_window || self.in_window(e.days))
            .map(|e| (e, crate::score::per_day(e.track.views, e.days)))
            .collect();
        v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(a.0.track.id.cmp(&b.0.track.id)));
        v.into_iter().take(n).map(|(e, _)| e.track.id.clone()).collect()
    }

    /// Aralık içinde eşikleri geçen, gösterilmemiş farklı şarkı sayısı (genişletme kararı için).
    fn qualified_count(&self, ex: &Exclusions) -> usize {
        let mut keys = HashSet::new();
        for (url, e) in &self.entries {
            if ex.seen.contains(url) || !self.in_window(e.days) || e.track.views < self.p.min_views {
                continue;
            }
            if self.base_score(e, 1).total < self.p.min_score {
                continue;
            }
            let k = core_key(&e.track.title);
            if !ex.archive_keys.contains(&k) {
                keys.insert(k);
            }
        }
        keys.len()
    }
}

/// İşleri çalıştırıp sonuçları havuza aktarır. İptal edilirse `false` döner.
async fn drain<S: ScSource>(
    src: &Arc<S>,
    sem: &Arc<Semaphore>,
    jobs: Vec<Job>,
    pool: &mut PoolState<'_>,
    rep: &Reporter,
    stage: &str,
    range: (f32, f32),
) -> bool {
    let mut set: JoinSet<TaskResult> = JoinSet::new();
    for job in jobs {
        spawn_job(&mut set, src, sem, job);
    }
    let total = set.len().max(1);
    let mut done = 0usize;
    rep.progress(range.0, format!("{stage} 0/{total}"), 0, total).await;
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(120));
    loop {
        if rep.cancelled() {
            set.abort_all();
            return false;
        }
        let next = tokio::select! {
            r = set.join_next() => r,
            _ = tick.tick() => continue,
        };
        let Some(joined) = next else { break };
        done += 1;
        match joined {
            Ok((curated, Ok(tracks))) => {
                for t in tracks {
                    pool.ingest(t, curated);
                }
            }
            _ => pool.stats.errors += 1,
        }
        let prog = range.0 + (done as f32 / total as f32) * (range.1 - range.0);
        rep.progress(prog, format!("{stage} {done}/{total} ({} parça)", pool.entries.len()), done, total).await;
    }
    true
}

/// Ağ + puanlama çekirdeği.
pub async fn discover<S: ScSource>(src: Arc<S>, p: &ScanParams, ex: &Exclusions, rep: &Reporter) -> Outcome {
    let req_start = src.sc().request_count();
    let now = Utc::now();
    let sem = Arc::new(Semaphore::new(CONCURRENCY));
    let mut pool = PoolState::new(p, now);
    let cancelled = |pool: PoolState<'_>| Outcome {
        cancelled: true,
        summary: "Tarama durduruldu.".into(),
        stats: pool.stats,
        ..Default::default()
    };

    // 1) Ana tarama
    let jobs = primary_jobs(p);
    rep.log(format!("{} kaynak taranıyor...", jobs.len())).await;
    if !drain(&src, &sem, jobs, &mut pool, rep, "Kaynaklar", (0.06, 0.70)).await {
        return cancelled(pool);
    }

    // 2) Benzer parçalar
    let mut used = HashSet::new();
    if is_search_source(p) {
        let seeds = pool.seeds(&used, RELATED_SEEDS, false);
        used.extend(seeds.iter().cloned());
        let jobs: Vec<Job> = seeds.into_iter().map(|id| Job { fetch: Fetch::Related { id }, curated: false }).collect();
        if !jobs.is_empty() {
            rep.log("Yükselen parçaların benzerleri taranıyor...".into()).await;
            if !drain(&src, &sem, jobs, &mut pool, rep, "Benzer parçalar", (0.70, 0.82)).await {
                return cancelled(pool);
            }
        }
    }

    // 3) Genişletme
    if p.expand && p.max_days > 0.0 && is_search_source(p) && pool.qualified_count(ex) < p.target_count {
        pool.stats.expanded = true;
        let mut jobs = expansion_jobs(p);
        let seeds = pool.seeds(&used, RELATED_SEEDS, true);
        used.extend(seeds.iter().cloned());
        jobs.extend(seeds.into_iter().map(|id| Job { fetch: Fetch::Related { id }, curated: false }));
        if !jobs.is_empty() {
            rep.log("Aralıkta yeterli parça yok; benzer ve daha eski parçalar taranıyor...".into()).await;
            if !drain(&src, &sem, jobs, &mut pool, rep, "Genişletiliyor", (0.82, 0.92)).await {
                return cancelled(pool);
            }
        }
    }

    rep.progress(0.94, "AI puanlama".into(), 0, 0).await;
    pool.stats.accepted = pool.entries.len();
    pool.stats.requests = src.sc().request_count().saturating_sub(req_start);
    let (candidates, stats) = rank_pool(&pool, ex);
    let summary = summarize(&candidates, p, &stats);
    Outcome { candidates, summary, cancelled: false, stats }
}

// ---------------------------------------------------------------------------
// Birleştirme, puanlama, sıralama
// ---------------------------------------------------------------------------

/// Sıralama kademeleri (küçük olan önce):
/// 0 = aralıkta, dinlenme ve puan eşiğini geçen (tam ölçüt)
/// 1 = aralıkta, dinlenme eşiğini geçen ama puanı düşük
/// 2 = genişletilmiş aralıkta, iki eşiği de geçen
/// 3 = aralıkta, dinlenmesi eşiğin altında (yeni yükselenler)
/// 4 = genişletilmiş aralıkta, diğerleri
/// 5 = daha önce gösterilmiş (yalnızca liste başka türlü dolmuyorsa)
pub fn tier(score: i32, views: i64, in_window: bool, seen: bool, p: &ScanParams) -> u8 {
    if seen {
        return 5;
    }
    let views_ok = views >= p.min_views;
    let score_ok = score >= p.min_score;
    match (in_window, views_ok, score_ok) {
        (true, true, true) => 0,
        (true, true, false) => 1,
        (false, true, true) => 2,
        (true, false, _) => 3,
        (false, _, _) => 4,
    }
}

pub const SEEN_TIER: u8 = 5;

/// Tür havuzu taramasında etiket, havuzun türünü gösterir (kanıtı varsa):
/// hardtekk taramasında "Super Slowed" başlıklı ama hardtekk etiketli parça "Hardtekk" görünür.
fn display_genre(g: &GenreInfo, source: &str) -> &'static str {
    if let Some(targets) = target_genres(source) {
        if !g.primary.map_or(false, |p| targets.contains(&p)) {
            if let Some(best) = targets
                .iter()
                .filter(|t| g.evidence(**t) >= 0.3)
                .max_by(|a, b| g.evidence(**a).partial_cmp(&g.evidence(**b)).unwrap_or(std::cmp::Ordering::Equal))
            {
                return best.label();
            }
        }
    }
    g.label()
}

struct Ranked {
    cand: Candidate,
    tier: u8,
    per_day: f64,
}

fn rank_pool(pool: &PoolState<'_>, ex: &Exclusions) -> (Vec<Candidate>, ScanStats) {
    let mut stats = pool.stats.clone();

    // Aynı şarkının yüklemelerini grupla.
    let mut groups: HashMap<String, Vec<(&String, &Entry)>> = HashMap::new();
    for (url, e) in &pool.entries {
        groups.entry(core_key(&e.track.title)).or_default().push((url, e));
    }

    let mut ranked: Vec<Ranked> = Vec::new();
    for (key, members) in groups {
        stats.merged += members.len() - 1;
        if key.chars().count() >= 4 && ex.archive_keys.contains(&key) {
            stats.in_archive += 1;
            continue;
        }
        let uploads = members
            .iter()
            .map(|(_, e)| fold_text(&e.track.uploader))
            .collect::<HashSet<_>>()
            .len()
            .max(1) as u32;
        // Şarkının herhangi bir yüklemesi gösterildiyse şarkı gösterilmiş sayılır.
        let seen = members.iter().any(|(u, _)| ex.seen.contains(*u));
        let (url, e, score) = members
            .iter()
            .map(|(u, e)| (*u, *e, pool.base_score(e, uploads)))
            .max_by(|a, b| {
                a.2.total
                    .cmp(&b.2.total)
                    .then(a.1.track.views.cmp(&b.1.track.views))
                    .then(b.0.cmp(a.0))
            })
            .expect("grup boş olamaz");
        let in_window = pool.in_window(e.days);
        let t = &e.track;
        let cand = Candidate {
            id: t.id.clone(),
            title: t.title.clone(),
            uploader: t.uploader.clone(),
            url: url.clone(),
            thumbnail: t.artwork_url.clone().unwrap_or_else(|| "/static/icon.png".into()),
            duration_str: format_duration(t.duration_secs),
            date_str: format_relative_time(t.created_at.as_deref(), pool.now),
            days_ago: (e.days * 10.0).round() / 10.0,
            views: t.views,
            likes: t.likes,
            score: score.total,
            reasons: score.reasons.iter().take(4).cloned().collect(),
            genre: display_genre(&e.genre, &pool.p.source).to_string(),
            per_day: score.per_day.round() as i64,
            uploads,
            previously_seen: seen,
            out_of_window: !in_window,
        };
        ranked.push(Ranked { tier: tier(score.total, t.views, in_window, seen, pool.p), per_day: score.per_day, cand });
    }

    ranked.sort_by(|a, b| {
        a.tier
            .cmp(&b.tier)
            .then(b.cand.score.cmp(&a.cand.score))
            .then(b.per_day.partial_cmp(&a.per_day).unwrap_or(std::cmp::Ordering::Equal))
            .then(a.cand.url.cmp(&b.cand.url))
    });

    let fresh = ranked.iter().filter(|r| r.tier < SEEN_TIER).count();
    let list: Vec<Candidate> = ranked
        .into_iter()
        .take(pool.p.target_count)
        .map(|r| r.cand)
        .collect();
    stats.seen_refill = list.len().saturating_sub(fresh.min(list.len()));
    (list, stats)
}

/// Kullanıcıya gösterilen özet.
pub fn summarize(list: &[Candidate], p: &ScanParams, s: &ScanStats) -> String {
    let day_label = if p.max_days > 0.0 { format!("son {} gün", p.max_days as i64) } else { "tüm zamanlar".into() };
    if list.is_empty() {
        let mut msg = String::from("Şarkı bulunamadı.");
        if s.errors > 0 {
            msg.push_str(&format!(" {} kaynak hata verdi.", s.errors));
        }
        msg.push_str(" Tarih aralığını veya minimum dinlenmeyi genişletmeyi deneyin.");
        return msg;
    }
    let mut n = [0usize; 6];
    for c in list {
        n[tier(c.score, c.views, !c.out_of_window, c.previously_seen, p) as usize] += 1;
    }
    let mut out = if n[0] == list.len() {
        format!("✓ {} şarkı bulundu — hepsi {}, {}+ dinlenme, {}+ puan.", list.len(), day_label, fmt_k(p.min_views as f64), p.min_score)
    } else {
        format!("✓ {} şarkı listelendi; {} tam ölçütte ({}).", list.len(), n[0], day_label)
    };
    let mut parts: Vec<String> = Vec::new();
    if n[1] > 0 {
        parts.push(format!("{} puanı eşiğin altında", n[1]));
    }
    if n[2] + n[4] > 0 {
        parts.push(format!("{} parça {} güne kadar genişletilmiş aralıktan", n[2] + n[4], expanded_window(p.max_days) as i64));
    }
    if n[3] > 0 {
        parts.push(format!("{} yeni yükselen (dinlenmesi {} altında)", n[3], fmt_k(p.min_views as f64)));
    }
    if n[5] > 0 {
        parts.push(format!("{} daha önce gösterilmişti", n[5]));
    }
    if !parts.is_empty() {
        out.push_str(&format!(" Tamamlama: {}.", parts.join(", ")));
    }
    let mut notes: Vec<String> = Vec::new();
    if s.merged > 0 {
        notes.push(format!("{} tekrar yükleme birleştirildi", s.merged));
    }
    if s.undownloadable > 0 {
        notes.push(format!("{} indirilemez (DRM/önizleme) parça elendi", s.undownloadable));
    }
    if s.in_archive > 0 {
        notes.push(format!("{} şarkı arşivde zaten var", s.in_archive));
    }
    if s.errors > 0 {
        notes.push(format!("{} kaynak hata verdi", s.errors));
    }
    if !notes.is_empty() {
        out.push_str(&format!(" ({})", notes.join(" · ")));
    }
    out
}

// ---------------------------------------------------------------------------
// Uygulama bağlantısı
// ---------------------------------------------------------------------------

/// Arşiv klasöründeki şarkıların ve kayıtlı başlıkların tekilleştirme anahtarları.
async fn archive_keys(state: &AppState) -> HashSet<String> {
    let dir = state.cfg.read().await.target_dir();
    let mut keys = HashSet::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let path = e.path();
            let is_audio = path
                .extension()
                .and_then(|x| x.to_str())
                .map(|x| matches!(x.to_ascii_lowercase().as_str(), "mp3" | "m4a" | "wav" | "flac" | "ogg"))
                .unwrap_or(false);
            if is_audio {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    keys.insert(core_key(stem));
                }
            }
        }
    }
    for m in state.meta.read().await.values() {
        if !m.title.trim().is_empty() {
            keys.insert(core_key(&m.title));
        }
    }
    keys.retain(|k| k.chars().count() >= 4);
    keys
}

#[allow(clippy::too_many_arguments)]
pub async fn run_scan(
    state: Arc<AppState>,
    source_type: String,
    custom_input: String,
    min_score: i32,
    target_count: usize,
    max_days: f64,
    min_views: i64,
    expand: bool,
) -> Result<()> {
    state.cancel_scan.store(false, Ordering::SeqCst);
    {
        let mut c = state.curator.write().await;
        c.scanning = true;
        c.candidates.clear();
        c.error = None;
        c.progress = 0.03;
        c.stage = "Kaynaklar hazırlanıyor".into();
        c.current.clear();
        c.current_url.clear();
    }

    let likes_user = if source_type == "my_likes" {
        let uid = state.auth.read().await.user_id.clone();
        if uid.is_empty() && !custom_input.trim().starts_with("http") {
            let mut c = state.curator.write().await;
            c.scanning = false;
            c.progress = 0.0;
            c.stage.clear();
            c.log = "Beğenileri taramak için SoundCloud profil linkinizi girin \
                     (ör. https://soundcloud.com/kullanici-adi)."
                .into();
            c.error = Some("Profil linki girilmedi.".into());
            return Ok(());
        }
        (!uid.is_empty()).then_some(uid)
    } else {
        None
    };

    let params = ScanParams {
        source: source_type,
        custom_input,
        min_score,
        target_count: target_count.max(1),
        max_days,
        min_views,
        expand,
        likes_user,
        channels: state.cfg.read().await.channels.clone(),
    };
    let ex = Exclusions { seen: state.seen.read().await.clone(), archive_keys: archive_keys(&state).await };

    let rep = Reporter::for_app(Arc::clone(&state));
    let out = discover(Arc::clone(&state), &params, &ex, &rep).await;

    if !out.cancelled {
        let mut seen = state.seen.write().await;
        for c in &out.candidates {
            seen.insert(c.url.clone());
        }
        save_seen(&seen);
    }

    let mut c = state.curator.write().await;
    c.scanning = false;
    c.progress = if out.cancelled { 0.0 } else { 1.0 };
    c.batch_index = 0;
    c.batch_total = 0;
    c.stage.clear();
    c.candidates = out.candidates;
    c.seen_count = state.seen.read().await.len();
    c.log = out.summary;
    Ok(())
}

// ---------------------------------------------------------------------------
// Testler
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn params(source: &str) -> ScanParams {
        ScanParams {
            source: source.into(),
            custom_input: String::new(),
            min_score: 65,
            target_count: 5,
            max_days: 7.0,
            min_views: 10_000,
            expand: true,
            likes_user: None,
            channels: Vec::new(),
        }
    }

    fn iso(days_ago: f64) -> String {
        (Utc::now() - chrono::Duration::seconds((days_ago * 86_400.0) as i64)).to_rfc3339()
    }

    fn track(id: &str, title: &str, uploader: &str, views: i64, days_ago: f64) -> Track {
        Track {
            id: id.into(),
            title: title.into(),
            uploader: uploader.into(),
            permalink_url: format!("https://soundcloud.com/{uploader}/{id}"),
            duration_secs: 140.0,
            views,
            likes: views / 30,
            reposts: views / 400,
            artwork_url: None,
            created_at: Some(iso(days_ago)),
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

    fn pool_with<'a>(p: &'a ScanParams, tracks: Vec<Track>) -> PoolState<'a> {
        let mut pool = PoolState::new(p, Utc::now());
        for t in tracks {
            pool.ingest(t, false);
        }
        pool
    }

    #[test]
    fn request_budget_per_scan() {
        for src in ["hardtekk", "phonk", "slowed_reverb", "all_viral"] {
            let p = params(src);
            let n = primary_jobs(&p).len() + RELATED_SEEDS + expansion_jobs(&p).len() + RELATED_SEEDS;
            assert!(n <= 35, "{src}: {n} istek");
        }
    }

    #[test]
    fn gates_filter_pool() {
        let p = params("hardtekk");
        let mut drm = track("2", "X HARDTEKK", "a", 50_000, 2.0);
        drm.has_media = true;
        let pool = pool_with(
            &p,
            vec![
                track("1", "SOMETIMES HARDTEKK", "a", 50_000, 2.0),
                drm,
                track("3", "Taylor Swift - Shake It Off", "b", 900_000, 2.0),
                track("4", "hardtekk podcast", "c", 50_000, 2.0),
                track("5", "Old HARDTEKK", "d", 50_000, 400.0),
            ],
        );
        assert_eq!(pool.entries.len(), 1);
        assert_eq!(pool.stats.undownloadable, 1);
        assert_eq!(pool.stats.off_genre, 1);
        assert_eq!(pool.stats.excluded, 1);
    }

    #[test]
    fn reference_uploader_bypasses_genre_gate() {
        let p = params("hardtekk");
        let pool = pool_with(&p, vec![track("1", "Gece", "low honor", 50_000, 2.0)]);
        assert_eq!(pool.entries.len(), 1);
    }

    #[test]
    fn reuploads_are_merged_with_trend_bonus() {
        let p = params("hardtekk");
        let pool = pool_with(
            &p,
            vec![
                track("1", "SOMETIMES (HARDTEKK) [Super Slowed]", "a", 80_000, 2.0),
                track("2", "Sometimes Hardtekk - slowed + reverb", "b", 30_000, 3.0),
                track("3", "Another Song HARDTEKK", "c", 40_000, 2.0),
            ],
        );
        let (list, stats) = rank_pool(&pool, &Exclusions::default());
        assert_eq!(list.len(), 2);
        assert_eq!(stats.merged, 1);
        let s = list.iter().find(|c| c.id == "1").expect("en güçlü yükleme temsil etmeli");
        assert_eq!(s.uploads, 2);
    }

    #[test]
    fn seen_tracks_only_fill_when_short_and_are_flagged() {
        let p = ScanParams { target_count: 2, ..params("hardtekk") };
        let pool = pool_with(
            &p,
            vec![
                track("1", "Alpha HARDTEKK", "a", 500_000, 1.0),
                track("2", "Beta HARDTEKK", "b", 20_000, 2.0),
                track("3", "Gamma HARDTEKK", "c", 1_000, 2.0),
            ],
        );
        let mut ex = Exclusions::default();
        ex.seen.insert("https://soundcloud.com/a/1".into());
        let (list, stats) = rank_pool(&pool, &ex);
        // Gösterilmiş en iyi parça yerine görülmemiş zayıf parçalar önce gelir.
        assert_eq!(list.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), vec!["2", "3"]);
        assert_eq!(stats.seen_refill, 0);

        let p3 = ScanParams { target_count: 3, ..params("hardtekk") };
        let pool = pool_with(
            &p3,
            vec![track("1", "Alpha HARDTEKK", "a", 500_000, 1.0), track("2", "Beta HARDTEKK", "b", 20_000, 2.0)],
        );
        let (list, stats) = rank_pool(&pool, &ex);
        assert_eq!(list.len(), 2);
        assert!(list[1].previously_seen);
        assert_eq!(stats.seen_refill, 1);
    }

    #[test]
    fn archive_songs_are_excluded() {
        let p = params("hardtekk");
        let pool = pool_with(&p, vec![track("1", "MONTAGEM CORAL HARDTEKK (slowed)", "a", 90_000, 2.0)]);
        let mut ex = Exclusions::default();
        ex.archive_keys.insert(core_key("Montagem Coral (Slowed + Reverb)"));
        let (list, stats) = rank_pool(&pool, &ex);
        assert!(list.is_empty());
        assert_eq!(stats.in_archive, 1);
    }

    #[test]
    fn tiers_prefer_in_window_rising_tracks() {
        let p = params("hardtekk");
        assert_eq!(tier(80, 50_000, true, false, &p), 0);
        assert_eq!(tier(40, 50_000, true, false, &p), 1);
        assert_eq!(tier(80, 50_000, false, false, &p), 2);
        assert_eq!(tier(90, 500, true, false, &p), 3);
        assert_eq!(tier(99, 500, false, false, &p), 4);
        assert_eq!(tier(99, 900_000, true, true, &p), 5);
        assert_eq!(expanded_window(3.0), 30.0);
        assert_eq!(expanded_window(30.0), 90.0);
        assert_eq!(expanded_window(0.0), 0.0);
    }

    #[test]
    fn window_respects_expand_flag() {
        let p = ScanParams { expand: false, ..params("hardtekk") };
        let pool = pool_with(&p, vec![track("1", "Old HARDTEKK", "a", 90_000, 20.0)]);
        assert!(pool.entries.is_empty());
        let p = params("hardtekk");
        let pool = pool_with(&p, vec![track("1", "Old HARDTEKK", "a", 90_000, 20.0), track("2", "Ancient HARDTEKK", "b", 900_000, 120.0)]);
        assert_eq!(pool.entries.len(), 1, "genişletme 30 günü aşmamalı");
        let (list, _) = rank_pool(&pool, &Exclusions::default());
        assert!(list[0].out_of_window);
    }

    #[test]
    fn created_filter_maps_days() {
        assert_eq!(created_filter(0.0), None);
        assert_eq!(created_filter(3.0), Some("last_week"));
        assert_eq!(created_filter(30.0), Some("last_month"));
        assert_eq!(created_filter(90.0), Some("last_year"));
    }

    #[test]
    fn summary_mentions_refill_and_merges() {
        let p = params("hardtekk");
        let list = vec![
            Candidate { score: 90, views: 50_000, ..Default::default() },
            Candidate { score: 90, views: 50_000, previously_seen: true, ..Default::default() },
        ];
        let s = summarize(&list, &p, &ScanStats { merged: 3, undownloadable: 2, ..Default::default() });
        assert!(s.contains("daha önce gösterilmişti"), "{s}");
        assert!(s.contains("3 tekrar yükleme"), "{s}");
        assert!(s.contains("DRM"), "{s}");
    }
}
