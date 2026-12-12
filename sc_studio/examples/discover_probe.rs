//! Keşif motorunu canlı SoundCloud'a karşı çalıştırır (giriş gerekmez).
//!
//! `cargo run --release --example discover_probe -- [kaynak ...] [--days N] [--views N]`
//! Varsayılan: hardtekk ve phonk, son 7 gün, 10K+ dinlenme, 15 parça.

use sc_studio::sc::ScClient;
use sc_studio::scan::{discover, Exclusions, Reporter, ScanParams};
use std::sync::Arc;
use std::time::Instant;

#[tokio::main]
async fn main() {
    let mut sources: Vec<String> = Vec::new();
    let mut days = 7.0;
    let mut views = 10_000;
    let mut expand = true;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--days" => days = args.next().and_then(|v| v.parse().ok()).unwrap_or(days),
            "--no-expand" => expand = false,
            "--views" => views = args.next().and_then(|v| v.parse().ok()).unwrap_or(views),
            _ => sources.push(a),
        }
    }
    if sources.is_empty() {
        sources = vec!["hardtekk".into(), "phonk".into()];
    }

    let sc = Arc::new(ScClient::new("").expect("istemci"));
    for source in sources {
        let p = ScanParams {
            source: source.clone(),
            custom_input: String::new(),
            min_score: 65,
            target_count: 15,
            max_days: days,
            min_views: views,
            expand,
            likes_user: None,
            channels: sc_studio::config::DEFAULT_CHANNELS.iter().map(|s| s.to_string()).collect(),
        };
        let started = Instant::now();
        let out = discover(Arc::clone(&sc), &p, &Exclusions::default(), &Reporter::console(false)).await;
        println!(
            "\n=== {source} · {} gün · {} istek · {:.1} sn · havuz {} · hata {} · DRM {} · tür dışı {} · birleşen {} · genişletme {} ===",
            days,
            out.stats.requests,
            started.elapsed().as_secs_f64(),
            out.stats.accepted,
            out.stats.errors,
            out.stats.undownloadable,
            out.stats.off_genre,
            out.stats.merged,
            out.stats.expanded,
        );
        println!("{}", out.summary);
        for (i, c) in out.candidates.iter().enumerate() {
            println!(
                "{:>2}. [{:>3}] {:<15} {:>9} dinl · {:>7}/gün · {:>4.1}g · {}x · {}{} — {} | {}",
                i + 1,
                c.score,
                c.genre,
                c.views,
                c.per_day,
                c.days_ago,
                c.uploads,
                if c.out_of_window { "[ESKİ] " } else { "" },
                c.title,
                c.uploader,
                c.reasons.join(", "),
            );
        }
    }
}
