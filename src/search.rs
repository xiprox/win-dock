//! Finding apps by what you type, and learning from what you pick.
//!
//! Matching ranks how a name matches: the whole name, its start, its initials ("vsc"), the
//! start of one of its words, several words' starts in order ("vis code"), and last any
//! letters in order. Learning works like Firefox's address bar "adaptive history": each launch
//! records what was typed and which app was picked, and later queries that the recorded text
//! starts with boost that app. Weights halve every two weeks, so habits can change.
//!
//! A pick that's corrected doesn't stick: launching one app and, within 15 s, picking another
//! for the same query (or one that extends it) takes the first pick's credit back.

use std::path::Path;

use crate::apps::AppEntry;

/// How fast learned weight fades.
const HALF_LIFE_MS: f64 = 14.0 * 24.0 * 3600.0 * 1000.0;
/// A second pick within this time, for the same query, corrects the first.
const CORRECTION_MS: u64 = 15_000;
/// Rank points per unit of learned weight, and the most learning can add.
const BOOST: f32 = 30.0;
const BOOST_MAX: f32 = 75.0;

/// How well `name` matches `query` (lowercased, trimmed): None when it doesn't.
pub fn score(query: &str, name: &str) -> Option<f32> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Some(0.0);
    }
    let n = name.to_lowercase();
    // Shorter names first among equal matches: "Chrome" before "Character Map" for "ch".
    let tiebreak = (n.chars().count() as f32 * 0.05).min(5.0);
    if n == q {
        return Some(100.0);
    }
    if n.starts_with(&q) {
        return Some(90.0 - tiebreak);
    }
    let words: Vec<&str> = n.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    // Initials: "vsc" for Visual Studio Code. Above a later word's start: "vs" means Visual
    // Studio sooner than "Developer PowerShell for VS 2022".
    let initials: String = words.iter().filter_map(|w| w.chars().next()).collect();
    if q.chars().count() >= 2 && !q.contains(' ') && initials.starts_with(&q) {
        return Some(82.0 - tiebreak);
    }
    if let Some(i) = words.iter().position(|w| w.starts_with(&q)) {
        return Some(80.0 - i as f32 - tiebreak);
    }
    // Several words typed: each must start a word of the name, in order ("vis code").
    let parts: Vec<&str> = q.split_whitespace().collect();
    if parts.len() > 1 {
        let mut at = 0;
        let all = parts.iter().all(|p| match words[at..].iter().position(|w| w.starts_with(p)) {
            Some(i) => {
                at += i + 1;
                true
            }
            None => false,
        });
        if all {
            return Some(78.0 - tiebreak);
        }
    }
    // Any letters in order, scored down by how spread out they are.
    if q.chars().count() >= 2 {
        let mut spread = 0usize;
        let mut it = n.chars();
        let mut last_hit = None;
        for (pos, qc) in q.chars().filter(|c| !c.is_whitespace()).enumerate() {
            let mut skipped = 0usize;
            loop {
                match it.next() {
                    Some(c) if c == qc => break,
                    Some(_) => skipped += 1,
                    None => return None,
                }
            }
            if last_hit.is_some() {
                spread += skipped;
            }
            last_hit = Some(pos);
        }
        return Some((50.0 - spread as f32 * 1.5).max(10.0) - tiebreak);
    }
    None
}

#[derive(Clone, Debug)]
struct Pick {
    input: String,
    id: String,
    weight: f32,
    at_ms: u64,
}

/// What was picked for what was typed.
#[derive(Default)]
pub struct Learned {
    picks: Vec<Pick>,
    /// The last launch: (query, app id, when), for corrections.
    last: Option<(String, String, u64)>,
}

fn decayed(weight: f32, at_ms: u64, now_ms: u64) -> f32 {
    let age = now_ms.saturating_sub(at_ms) as f64;
    (weight as f64 * 0.5f64.powf(age / HALF_LIFE_MS)) as f32
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

impl Learned {
    /// Reads `input \t id \t weight \t at_ms` lines.
    pub fn load(path: &Path) -> Self {
        let mut l = Learned::default();
        let Ok(text) = std::fs::read_to_string(path) else { return l };
        for line in text.lines() {
            let mut f = line.split('\t');
            if let (Some(input), Some(id), Some(w), Some(at)) = (f.next(), f.next(), f.next(), f.next()) {
                if let (Ok(weight), Ok(at_ms)) = (w.parse(), at.parse()) {
                    l.picks.push(Pick { input: input.to_string(), id: id.to_string(), weight, at_ms });
                }
            }
        }
        l
    }

    pub fn save(&self, path: &Path) {
        let mut s = String::new();
        for p in &self.picks {
            s.push_str(&format!("{}\t{}\t{:.4}\t{}\n", p.input, p.id, p.weight, p.at_ms));
        }
        let _ = std::fs::write(path, s);
    }

    /// What learning adds to `id`'s rank for `query`.
    pub fn boost(&self, query: &str, id: &str, now_ms: u64) -> f32 {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return 0.0;
        }
        let w: f32 = self.picks.iter().filter(|p| p.id == id && p.input.starts_with(&q)).map(|p| decayed(p.weight, p.at_ms, now_ms)).sum();
        (w * BOOST).min(BOOST_MAX)
    }

    /// Records a launch of `id` from `query`.
    pub fn record(&mut self, query: &str, id: &str, now_ms: u64) {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return;
        }
        // A different pick for the same query right after: the first one was a mistake.
        if let Some((lq, lid, at)) = self.last.take() {
            let related = q.starts_with(&lq) || lq.starts_with(&q);
            if lid != id && related && now_ms.saturating_sub(at) < CORRECTION_MS {
                if let Some(p) = self.picks.iter_mut().find(|p| p.input == lq && p.id == lid) {
                    p.weight = (decayed(p.weight, p.at_ms, now_ms) - 1.0).max(0.0);
                    p.at_ms = now_ms;
                }
            }
        }
        match self.picks.iter_mut().find(|p| p.input == q && p.id == id) {
            Some(p) => {
                p.weight = decayed(p.weight, p.at_ms, now_ms) + 1.0;
                p.at_ms = now_ms;
            }
            None => self.picks.push(Pick { input: q.clone(), id: id.to_string(), weight: 1.0, at_ms: now_ms }),
        }
        self.last = Some((q, id.to_string(), now_ms));
        // Forget what has faded away, and keep the file small.
        self.picks.retain(|p| decayed(p.weight, p.at_ms, now_ms) >= 0.05);
        if self.picks.len() > 2000 {
            self.picks.sort_by(|a, b| decayed(b.weight, b.at_ms, now_ms).total_cmp(&decayed(a.weight, a.at_ms, now_ms)));
            self.picks.truncate(2000);
        }
    }
}

/// The apps matching `query`, best first: (index into `apps`, rank).
pub fn rank(apps: &[AppEntry], query: &str, learned: &Learned, now_ms: u64) -> Vec<(usize, f32)> {
    let mut out: Vec<(usize, f32)> = apps
        .iter()
        .enumerate()
        .filter_map(|(i, a)| score(query, &a.name).map(|s| (i, s + learned.boost(query, &a.id, now_ms))))
        .collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| apps[a.0].name.to_lowercase().cmp(&apps[b.0].name.to_lowercase())));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apps(names: &[&str]) -> Vec<AppEntry> {
        names.iter().map(|n| AppEntry { name: n.to_string(), id: n.to_lowercase().replace(' ', "-") }).collect()
    }

    fn top(list: &[AppEntry], q: &str, l: &Learned, now: u64) -> String {
        rank(list, q, l, now).first().map(|(i, _)| list[*i].name.clone()).unwrap_or_default()
    }

    #[test]
    fn matches_by_start_words_and_initials() {
        let list = apps(&["Visual Studio Code", "Google Chrome", "Character Map", "Chess", "Steam"]);
        let l = Learned::default();
        assert_eq!(top(&list, "vsc", &l, 0), "Visual Studio Code");
        assert_eq!(top(&list, "code", &l, 0), "Visual Studio Code");
        assert_eq!(top(&list, "vis code", &l, 0), "Visual Studio Code");
        assert_eq!(top(&list, "chrome", &l, 0), "Google Chrome");
        assert_eq!(top(&list, "ste", &l, 0), "Steam");
        // A name's start beats a later word's start.
        assert_eq!(top(&list, "ch", &l, 0), "Chess");
        assert!(score("zz", "Steam").is_none());
    }

    #[test]
    fn initials_beat_a_later_word() {
        let list = apps(&["Developer PowerShell for VS 2022", "Visual Studio Code", "Microsoft Store"]);
        let l = Learned::default();
        assert_eq!(top(&list, "vs", &l, 0), "Visual Studio Code");
        // A later word still counts when nothing has those initials.
        assert_eq!(top(&list, "store", &l, 0), "Microsoft Store");
    }

    #[test]
    fn one_pick_teaches_a_query() {
        let list = apps(&["Google Chrome", "Chess", "Character Map"]);
        let mut l = Learned::default();
        assert_eq!(top(&list, "ch", &l, 0), "Chess");
        l.record("ch", "google-chrome", 1_000);
        assert_eq!(top(&list, "ch", &l, 2_000), "Google Chrome");
        // Typing less of what was recorded counts too.
        assert_eq!(top(&list, "c", &l, 2_000), "Google Chrome");
    }

    #[test]
    fn a_corrected_pick_does_not_stick() {
        let list = apps(&["Google Chrome", "Chess"]);
        let mut l = Learned::default();
        l.record("ch", "google-chrome", 0);
        l.record("ch", "google-chrome", 60_000);
        // A slip: Chess launched, then Chrome picked again right away.
        l.record("ch", "chess", 120_000);
        l.record("ch", "google-chrome", 125_000);
        assert_eq!(top(&list, "ch", &l, 130_000), "Google Chrome");
        assert!(l.boost("ch", "chess", 130_000) < 1.0);
    }

    #[test]
    fn two_picks_far_apart_both_count() {
        let mut l = Learned::default();
        l.record("ch", "chess", 0);
        l.record("ch", "google-chrome", 60_000);
        assert!(l.boost("ch", "chess", 60_000) > 25.0);
        assert!(l.boost("ch", "google-chrome", 60_000) > 25.0);
    }

    #[test]
    fn weight_halves_in_two_weeks() {
        let mut l = Learned::default();
        l.record("st", "steam", 0);
        let fresh = l.boost("st", "steam", 0);
        let later = l.boost("st", "steam", HALF_LIFE_MS as u64);
        assert!((later - fresh / 2.0).abs() < 0.01);
    }
}
