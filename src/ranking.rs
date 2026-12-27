//! Predicts which articles someone will read or save, from the ones they read or saved before.
//!
//! A logistic regression over three things: how often they do that with the feed,
//! the words in the post, and its length. The feed's rate does most of the work;
//! the words mostly help order posts within one feed.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

/// Below this many articles read or saved there is nothing useful to learn from.
pub const MIN_ENGAGED: usize = 5;
const MAX_BODY_CHARS: usize = 3000;
const MIN_DOC_FREQ: u32 = 3;
const MAX_DOC_SHARE: f64 = 0.3;
/// How many average posts a feed's rate is blended with.
const PRIOR_STRENGTH: f64 = 5.0;
/// An article counts half as much toward its feed's rate after this many days, so the rate
/// follows what the reader does now.
const HALF_LIFE_DAYS: f64 = 30.0;
/// The age given to articles that are no longer stored.
const HISTORY_DAYS: f64 = 90.0;
const MAX_NEWTON_STEPS: usize = 20;
const MAX_CG_STEPS: usize = 60;
const WHY_TERMS: usize = 3;
/// Mentions a word needs before it is given as a reason; the title counts twice. Words
/// used in passing carry weight too, but don't tell the reader anything.
const WHY_MENTIONS: usize = 3;

const STOPWORDS: &str = "about above after again against all also am an and any are aren as at back be because been \
    before being below between both but by can cannot could couldn did didn do does doesn doing don down during each even \
    few first for from further get got had hadn has hasn have haven having he her here hers herself him himself his how \
    however if in into is isn it its itself just know last like ll made make many may me might more most much must my \
    myself new no nor not now of off on once one only or other our ours ourselves out over own part people re really \
    said same say see she should shouldn since so some still such take than that the their theirs them themselves then \
    there these they thing things think this those through time to too two under until up us use used ve very via want \
    was wasn way we well were weren what when where which while who whom why will with won would wouldn year years yes \
    you your yours yourself yourselves https http www com org html amp nbsp";

#[derive(Debug, Clone, Default)]
pub struct Doc {
    pub feed_id: i64,
    pub title: String,
    pub body: String,
    /// The user read, opened, starred or saved it.
    pub engaged: bool,
    /// Counts as passed over if the user did not engage with it.
    pub settled: bool,
    pub age_days: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FeedCounts {
    pub seen: u32,
    pub engaged: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ranked {
    pub score: f64,
    pub feed: FeedCounts,
    pub terms: Vec<String>,
}

type Sparse = Vec<(u32, f64)>;

/// Scores every document, or returns `None` when there are too few engaged ones to learn from.
/// `history` holds counts for articles that are no longer stored.
pub fn rank(docs: &[Doc], history: &HashMap<i64, FeedCounts>) -> Option<Vec<Ranked>> {
    let train: Vec<usize> = (0..docs.len()).filter(|&i| docs[i].engaged || docs[i].settled).collect();
    let positives = train.iter().filter(|&&i| docs[i].engaged).count();
    if positives < MIN_ENGAGED || positives == train.len() {
        return None;
    }

    let mut feeds = history.clone();
    // Seen and engaged, weighted by age.
    let recency = |days: f64| 0.5_f64.powf(days.max(0.0) / HALF_LIFE_DAYS);
    let mut rates: HashMap<i64, (f64, f64)> = history
        .iter()
        .map(|(&id, c)| (id, (f64::from(c.seen) * recency(HISTORY_DAYS), f64::from(c.engaged) * recency(HISTORY_DAYS))))
        .collect();
    for &i in &train {
        let d = &docs[i];
        let c = feeds.entry(d.feed_id).or_default();
        c.seen += 1;
        c.engaged += u32::from(d.engaged);
        let w = recency(d.age_days);
        let r = rates.entry(d.feed_id).or_default();
        r.0 += w;
        r.1 += if d.engaged { w } else { 0.0 };
    }
    let (seen, engaged) = rates.values().fold((0.0, 0.0), |(n, p), r| (n + r.0, p + r.1));
    let base = engaged / seen;
    let logit = |engaged: f64, seen: f64| {
        let p = ((engaged + base * PRIOR_STRENGTH) / (seen + PRIOR_STRENGTH)).clamp(1e-4, 1.0 - 1e-4);
        (p / (1.0 - p)).ln()
    };

    let words: Vec<Vec<String>> = docs.iter().map(tokens).collect();
    let vocab = Vocabulary::build(train.iter().map(|&i| &words[i]), train.len());
    let mut in_train = vec![false; docs.len()];
    for &i in &train {
        in_train[i] = true;
    }
    // A training post must not see its own outcome in its feed's rate.
    let dense: Vec<[f64; 2]> = docs
        .iter()
        .zip(&words)
        .enumerate()
        .map(|(i, (d, w))| {
            let (seen, engaged) = rates.get(&d.feed_id).copied().unwrap_or_default();
            let own = if in_train[i] { recency(d.age_days) } else { 0.0 };
            let own_engaged = if d.engaged { own } else { 0.0 };
            [logit((engaged - own_engaged).max(0.0), (seen - own).max(0.0)), (w.len() as f64).ln_1p()]
        })
        .collect();
    let scale = Scale::fit(train.iter().map(|&i| dense[i]));

    let terms = vocab.idf.len() as u32;
    let rows: Vec<Sparse> = words
        .iter()
        .zip(&dense)
        .map(|(w, d)| {
            let mut row = vocab.row(w);
            let [rate, length] = scale.apply(*d);
            row.extend([(terms, rate), (terms + 1, length), (terms + 2, 1.0)]);
            row
        })
        .collect();
    let x: Vec<&Sparse> = train.iter().map(|&i| &rows[i]).collect();
    let y: Vec<bool> = train.iter().map(|&i| docs[i].engaged).collect();
    let w = fit(&x, &y, terms as usize + 3);

    Some(
        docs.iter()
            .zip(&rows)
            .zip(&words)
            .map(|((d, row), words)| Ranked {
                score: dot(row, &w),
                feed: feeds.get(&d.feed_id).copied().unwrap_or_default(),
                terms: vocab.explain(&row[..row.len() - 3], words, &w),
            })
            .collect(),
    )
}

fn tokens(d: &Doc) -> Vec<String> {
    let title = d.title.to_lowercase();
    let body: String = d.body.chars().take(MAX_BODY_CHARS).collect::<String>().to_lowercase();
    [&title, &title, &body]
        .into_iter()
        .flat_map(|s| s.split(|c: char| !c.is_alphanumeric()))
        .filter(|t| t.chars().nth(1).is_some())
        .map(str::to_owned)
        .collect()
}

struct Vocabulary {
    index: HashMap<String, u32>,
    names: Vec<String>,
    idf: Vec<f64>,
}

impl Vocabulary {
    fn build<'a>(docs: impl Iterator<Item = &'a Vec<String>>, count: usize) -> Self {
        let stop: HashSet<&str> = STOPWORDS.split_whitespace().collect();
        let mut freq: HashMap<&str, u32> = HashMap::new();
        for d in docs {
            for t in d.iter().map(String::as_str).collect::<HashSet<_>>() {
                *freq.entry(t).or_default() += 1;
            }
        }
        let max = (count as f64 * MAX_DOC_SHARE).max(f64::from(MIN_DOC_FREQ));
        let mut kept: Vec<(&str, u32)> = freq
            .into_iter()
            .filter(|&(t, n)| n >= MIN_DOC_FREQ && f64::from(n) <= max && !stop.contains(t))
            .collect();
        kept.sort_unstable();
        Self {
            index: kept.iter().enumerate().map(|(i, (t, _))| ((*t).to_owned(), i as u32)).collect(),
            names: kept.iter().map(|(t, _)| (*t).to_owned()).collect(),
            idf: kept.iter().map(|&(_, n)| ((1.0 + count as f64) / (1.0 + f64::from(n))).ln() + 1.0).collect(),
        }
    }

    fn row(&self, words: &[String]) -> Sparse {
        let mut counts: HashMap<u32, f64> = HashMap::new();
        for i in words.iter().filter_map(|w| self.index.get(w)) {
            *counts.entry(*i).or_default() += 1.0;
        }
        let mut row: Sparse = counts.into_iter().map(|(i, n)| (i, (1.0 + n.ln()) * self.idf[i as usize])).collect();
        row.sort_unstable_by_key(|&(i, _)| i);
        let norm = row.iter().map(|(_, v)| v * v).sum::<f64>().sqrt();
        for (_, v) in &mut row {
            *v /= norm;
        }
        row
    }

    fn explain(&self, row: &[(u32, f64)], words: &[String], w: &[f64]) -> Vec<String> {
        let mentioned = |i: u32| words.iter().filter(|w| **w == self.names[i as usize]).count() >= WHY_MENTIONS;
        let mut parts: Vec<(f64, u32)> =
            row.iter().map(|&(i, v)| (v * w[i as usize], i)).filter(|&(c, i)| c > 0.05 && self.is_word(i)).collect();
        parts.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(Ordering::Equal));
        parts
            .iter()
            .filter(|&&(_, i)| mentioned(i))
            .take(WHY_TERMS)
            .map(|&(_, i)| self.names[i as usize].clone())
            .collect()
    }

    fn is_word(&self, i: u32) -> bool {
        let t = &self.names[i as usize];
        t.chars().count() > 2 && t.chars().all(char::is_alphabetic)
    }
}

struct Scale {
    mean: [f64; 2],
    sd: [f64; 2],
}

impl Scale {
    fn fit(rows: impl Iterator<Item = [f64; 2]> + Clone) -> Self {
        let n = rows.clone().count() as f64;
        let mean = [0, 1].map(|k| rows.clone().map(|r| r[k]).sum::<f64>() / n);
        let sd = [0, 1].map(|k| {
            let s = (rows.clone().map(|r| (r[k] - mean[k]).powi(2)).sum::<f64>() / n).sqrt();
            if s > 1e-9 { s } else { 1.0 }
        });
        Self { mean, sd }
    }

    fn apply(&self, r: [f64; 2]) -> [f64; 2] {
        [0, 1].map(|k| (r[k] - self.mean[k]) / self.sd[k])
    }
}

fn dot(row: &[(u32, f64)], w: &[f64]) -> f64 {
    row.iter().map(|&(i, v)| v * w[i as usize]).sum()
}

fn inner(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Class-balanced, L2-regularised logistic regression by Newton's method,
/// solving each step with conjugate gradients.
fn fit(x: &[&Sparse], y: &[bool], dims: usize) -> Vec<f64> {
    let pos = y.iter().filter(|&&v| v).count() as f64;
    let n = y.len() as f64;
    let weight = |engaged: bool| n / (2.0 * if engaged { pos } else { n - pos });
    let loss = |w: &[f64]| {
        let fit: f64 = x
            .iter()
            .zip(y)
            .map(|(r, &s)| {
                let m = if s { -dot(r, w) } else { dot(r, w) };
                weight(s) * (m.max(0.0) + (-m.abs()).exp().ln_1p())
            })
            .sum();
        fit + 0.5 * inner(w, w)
    };

    let mut w = vec![0.0; dims];
    let mut current = loss(&w);
    for _ in 0..MAX_NEWTON_STEPS {
        let mut grad = w.clone();
        let mut curve = Vec::with_capacity(x.len());
        for (r, &s) in x.iter().zip(y) {
            let p = 1.0 / (1.0 + (-dot(r, &w)).exp());
            let e = weight(s) * (p - f64::from(u8::from(s)));
            for &(i, v) in *r {
                grad[i as usize] += e * v;
            }
            curve.push(weight(s) * p * (1.0 - p));
        }
        let size = inner(&grad, &grad);
        if size.sqrt() < 1e-3 {
            break;
        }

        let mut step = vec![0.0; dims];
        let mut residual: Vec<f64> = grad.iter().map(|g| -g).collect();
        let mut dir = residual.clone();
        let mut rr = size;
        for _ in 0..MAX_CG_STEPS {
            let mut hd = dir.clone();
            for (r, c) in x.iter().zip(&curve) {
                let e = c * dot(r, &dir);
                for &(i, v) in *r {
                    hd[i as usize] += e * v;
                }
            }
            let a = rr / inner(&dir, &hd);
            for i in 0..dims {
                step[i] += a * dir[i];
                residual[i] -= a * hd[i];
            }
            let next = inner(&residual, &residual);
            if next < size * 1e-6 {
                break;
            }
            for i in 0..dims {
                dir[i] = residual[i] + next / rr * dir[i];
            }
            rr = next;
        }

        let slope = inner(&grad, &step);
        let mut t = 1.0;
        let accepted = loop {
            let next: Vec<f64> = w.iter().zip(&step).map(|(a, b)| a + t * b).collect();
            let l = loss(&next);
            if l <= current + 1e-4 * t * slope {
                break Some((next, l));
            }
            t *= 0.5;
            if t < 1e-6 {
                break None;
            }
        };
        let Some((next, l)) = accepted else { break };
        w = next;
        current = l;
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(feed_id: i64, title: &str, engaged: bool) -> Doc {
        Doc { feed_id, title: title.into(), body: String::new(), engaged, settled: true, age_days: 10.0 }
    }

    /// Feed 1 is read half the time, always for housing; feed 2 never is.
    fn corpus() -> Vec<Doc> {
        let mut docs = Vec::new();
        for _ in 0..10 {
            docs.push(doc(1, "housing zoning reform", true));
            docs.push(doc(1, "football weekend scores", false));
            docs.push(doc(2, "football weekend recap", false));
            docs.push(doc(2, "gadget review roundup", false));
        }
        docs
    }

    #[test]
    fn learns_feed_and_topic() {
        let mut docs = corpus();
        let n = docs.len();
        for (feed, title) in [(1, "zoning fight"), (1, "football fight"), (2, "football fight"), (3, "football fight")] {
            docs.push(Doc { settled: false, body: title.into(), ..doc(feed, title, false) });
        }
        let r = rank(&docs, &HashMap::new()).unwrap();
        let s: Vec<f64> = r[n..].iter().map(|r| r.score).collect();
        assert!(s[0] > s[1], "topic orders posts within a feed: {s:?}");
        assert!(s[1] > s[2], "the feed's rate orders the same post: {s:?}");
        assert!(s[3] > s[2], "an unknown feed beats one that is never read: {s:?}");
        assert_eq!(r[n].feed, FeedCounts { seen: 20, engaged: 10 });
        assert_eq!(r[n].terms, ["zoning"]);
    }

    #[test]
    fn history_counts_toward_the_feed_rate() {
        let mut docs = corpus();
        docs.push(Doc { settled: false, ..doc(3, "football fight", false) });
        let before = rank(&docs, &HashMap::new()).unwrap().pop().unwrap();
        let history = HashMap::from([(3, FeedCounts { seen: 10, engaged: 9 })]);
        let after = rank(&docs, &history).unwrap().pop().unwrap();
        assert!(after.score > before.score);
        assert_eq!(after.feed, FeedCounts { seen: 10, engaged: 9 });
    }

    #[test]
    fn needs_some_engagement() {
        let docs: Vec<Doc> = (0..20).map(|i| doc(1, "post", i < 4)).collect();
        assert!(rank(&docs, &HashMap::new()).is_none());
        assert!(rank(&[], &HashMap::new()).is_none());
    }

    #[test]
    fn recent_behaviour_counts_for_more() {
        let mut docs = corpus();
        for i in 0..20 {
            // Feed 3 used to be read and feed 4 is read now, equally often.
            docs.push(Doc { age_days: if i < 10 { 80.0 } else { 5.0 }, ..doc(3, "gadget review", i < 10) });
            docs.push(Doc { age_days: if i < 10 { 80.0 } else { 5.0 }, ..doc(4, "gadget review", i >= 10) });
        }
        docs.extend([3, 4].map(|feed| Doc { settled: false, ..doc(feed, "gadget review", false) }));
        let r = rank(&docs, &HashMap::new()).unwrap();
        let [old, new] = &r[r.len() - 2..] else { unreachable!() };
        assert_eq!(old.feed, new.feed);
        assert!(new.score > old.score);
    }
}
