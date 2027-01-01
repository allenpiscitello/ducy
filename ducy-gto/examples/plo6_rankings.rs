//! Tests ways of ranking six-card PLO starting hands against how the hands
//! do when played (#369).
//!
//! **The judge** (`play`): a heads-up PLO blueprint plays itself. Each deal
//! is two hands and a board, played twice with the seats swapped, and each
//! play is worth its exact expectation over both players' mixed strategies
//! (the whole betting tree is walked with the blueprint's probabilities),
//! so the only noise left is the cards. Every dealt hand is recorded from
//! the button and from the big blind with its net big blinds.
//!
//!     cargo run --release -p ducy-gto --example plo6_rankings -- play \
//!         --cards cards.bin --blueprint blueprint.bin --bb 100 \
//!         --deals 1000000 --name nf2000m --dir results/
//!
//! writes `results/judge-nf2000m-100bb.bin`. `--stack 200` plays the
//! `--bb 100` blueprint with 200 big blind stacks, approximately: when its
//! tree has both players all-in they get the whole deeper stack in, as
//! `PloGtoBot` does off its tree (file `judge-<name>-200bb-approx.bin`).
//! Records are 12 bytes: six cards, the seat (0 button, 1 big blind), a
//! spare byte, and the net big blinds as an `f32`; each deal's four in the
//! order (A button, B big blind, A big blind, B button).
//!
//! **The rankings** (`score`): for every recorded hand, its qualities
//! (`ducy_gto::omaha::qualities`) and six rankings:
//!
//! 1. ducy's percentile (`omaha_rank_model`, PLO6);
//! 2. the hand-built score (`qualities::hand_built_score`);
//! 3. nut hits alone (share of sampled rivers where it has the nuts);
//! 4. equity against a random hand (sampled);
//! 5. Ducybot's own preflop: how often the blueprint raises first in, plus
//!    how often its big blind 3-bets and continues against an open;
//! 6. a least-squares fit of the judge's result on the qualities,
//!    cross-fitted (fitted on one half of the deals, scored on the other).
//!
//! Each is scored against every judge given, into a markdown report:
//!
//!     cargo run --release -p ducy-gto --example plo6_rankings -- score \
//!         --cards cards.bin --blueprint blueprint.bin --bb 100 \
//!         --judge "100 BB=results/judge-nf2000m-100bb.bin" \
//!         --judge "200 BB=results/judge-nf-200bb.bin" --report report.md
//!
//! Qualities and ranking scores are cached next to each results file
//! (`.q`), so scoring again is quick.
//!
//! **Replays** (`sweep`): `play` also writes `<results>.lines`, each hand's
//! exact value after each of the button's first actions and of the big
//! blind's actions facing a raise (six `f32`s per record). `sweep` lets a
//! ranking pick which hands play there, at Ducybot's own share of hands or
//! tighter, with Ducybot's mix deciding how, valued exactly on the same
//! hands; it sweeps the hand-built score's weights and checks the best on
//! fresh deals:
//!
//!     ... plo6_rankings -- sweep --cards cards.bin --blueprint blueprint.bin \
//!         --results results/judge-nf2000m-100bb.bin \
//!         --confirm results/judge-nf2000m-100bb-s2.bin --report sweep.md
//!
//! **One hand** (`rollout`): `--hand "As Ks Ah Kh Qd Jc" --deals 20000`
//! prints its value with a 95% interval
//! (`ducy_gto::omaha::selfplay::fixed_hand_value`).

use std::{
    collections::HashMap,
    fmt::Write as _,
    io::{Read, Write},
    time::Instant,
};

use ducy_gto::{
    Rng,
    holdem::{
        blueprint::Blueprint,
        cards::{Card, rank, suit, to_string},
        hunl::{BettingTree, Buckets, HunlAction, HunlConfig},
    },
    omaha::{
        abstraction::{PloAbstraction, playability},
        bot::load_blueprint,
        qualities::{NutBoards, Qualities, hand_built_score},
        selfplay::{expected, fixed_hand_value},
        showdown::draw,
    },
};
use rayon::prelude::*;

const H: usize = 6;
const RECORD: usize = 12;
/// Per record in the `.lines` file: six `f32`s (see [`lines`]).
const LINE_RECORD: usize = 24;

fn main() {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_default();
    let rest: Vec<String> = args.collect();
    match cmd.as_str() {
        "play" => play(&rest),
        "score" => score(&rest),
        "sweep" => sweep(&rest),
        "rollout" => rollout(&rest),
        _ => panic!("usage: plo6_rankings play|score [options]"),
    }
}

/// Options as `--flag value`, repeatable.
fn options(args: &[String]) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let v = it.next().unwrap_or_else(|| panic!("{flag} needs a value"));
        out.entry(flag.trim_start_matches("--").to_string())
            .or_default()
            .push(v.clone());
    }
    out
}

fn one<'a>(o: &'a HashMap<String, Vec<String>>, k: &str) -> Option<&'a str> {
    o.get(k).and_then(|v| v.last()).map(|s| s.as_str())
}

fn num(o: &HashMap<String, Vec<String>>, k: &str, default: u64) -> u64 {
    one(o, k).map_or(default, |v| v.replace('_', "").parse().expect("a number"))
}

fn setup_threads(o: &HashMap<String, Vec<String>>) {
    let threads = num(o, "threads", 8) as usize;
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .ok();
}

fn load(o: &HashMap<String, Vec<String>>) -> (PloAbstraction, Blueprint, BettingTree, HunlConfig) {
    let cards = PloAbstraction::load(
        &std::fs::read(one(o, "cards").expect("--cards")).expect("read --cards"),
    )
    .expect("a PLO abstraction");
    assert_eq!(cards.config.hole_cards, H, "six-card cards");
    let config = HunlConfig::pot_limit_omaha_lean(num(o, "bb", 100));
    let (bp, tree) = load_blueprint(
        &config,
        &cards,
        &std::fs::read(one(o, "blueprint").expect("--blueprint")).expect("read --blueprint"),
    )
    .expect("a blueprint for these cards at this depth");
    (cards, bp, tree, config)
}

/// The index of the (first) raise among a node's actions.
fn raise_index(n: &ducy_gto::holdem::hunl::Node) -> usize {
    n.actions
        .iter()
        .position(|a| matches!(a, HunlAction::Raise(_) | HunlAction::Bet(_)))
        .expect("a raise")
}

/// Most actions at the first two preflop decisions.
const LINES: usize = 4;

/// A deal's value to the button (chips), and its value split by the first
/// preflop decisions, for replaying other preflop choices on the same hands
/// (both in chips; unused slots NaN):
/// - the button's value after each of its first actions, Ducybot playing
///   the rest;
/// - the big blind's: what it gets when the button doesn't raise, the
///   chance the button raises, then its value after each of its actions
///   facing the raise.
fn lines(
    tree: &BettingTree,
    bp: &Blueprint,
    buckets: &[[u16; 4]; 2],
    showdown: f64,
    deep: Option<u64>,
) -> (f64, [f32; LINES + 2], [f32; LINES + 2]) {
    let root = &tree.nodes[0];
    let p = bp.probs(0, buckets[0][0]);
    let v: Vec<f64> = root
        .children
        .iter()
        .map(|&c| expected(tree, bp, c, buckets, showdown, deep))
        .collect();
    let total: f64 = p.iter().zip(&v).map(|(p, v)| p * v).sum();
    let r = raise_index(root);
    let open = root.children[r];
    let on = &tree.nodes[open as usize];
    let mut button = [f32::NAN; LINES + 2];
    for (i, x) in v.iter().enumerate() {
        button[i] = *x as f32;
    }
    let mut big = [f32::NAN; LINES + 2];
    let others: f64 = (0..v.len()).filter(|&i| i != r).map(|i| p[i] * v[i]).sum();
    big[0] = -others as f32;
    big[1] = p[r] as f32;
    for (i, &c) in on.children.iter().enumerate() {
        big[2 + i] = -expected(tree, bp, c, buckets, showdown, deep) as f32;
    }
    (total, button, big)
}

fn play(args: &[String]) {
    let o = options(args);
    setup_threads(&o);
    let (cards, bp, tree, config) = load(&o);
    let bb = config.stack / config.big_blind;
    let stack = num(&o, "stack", bb);
    let deep = (stack != bb).then_some(stack * config.big_blind);
    let deals = num(&o, "deals", 100_000);
    let seed = num(&o, "seed", 1);
    let name = one(&o, "name").unwrap_or("judge");
    let dir = one(&o, "dir").unwrap_or(".");
    let path = format!(
        "{dir}/judge-{name}-{stack}bb{}{}.bin",
        if deep.is_some() { "-approx" } else { "" },
        if seed == 1 {
            String::new()
        } else {
            format!("-s{seed}")
        }
    );
    println!(
        "PLO6 {bb} BB blueprint, {stack} BB stacks{}: {} betting nodes; {deals} deals to {path}",
        if deep.is_some() { " (approximate)" } else { "" },
        tree.nodes.len()
    );
    let start = Instant::now();
    let chunk = 2000u64;
    let chunks = deals.div_ceil(chunk);
    let mut file = std::io::BufWriter::new(std::fs::File::create(&path).expect("create results"));
    let mut extra = std::io::BufWriter::new(
        std::fs::File::create(format!("{path}.lines")).expect("create the lines file"),
    );
    let mut done = 0u64;
    let mut sum = [0.0f64; 2];
    // Batches of chunks, written in order as they finish.
    let batch = 64u64;
    for first in (0..chunks).step_by(batch as usize) {
        let results: Vec<(Vec<u8>, Vec<u8>)> = (first..(first + batch).min(chunks))
            .into_par_iter()
            .map(|c| {
                let mut rng = Rng::for_iteration(seed, c);
                let n = chunk.min(deals - c * chunk);
                let mut out = Vec::with_capacity(n as usize * 4 * RECORD);
                let mut more = Vec::with_capacity(n as usize * 4 * LINE_RECORD);
                for _ in 0..n {
                    let mut used = 0u64;
                    let a: [Card; H] = std::array::from_fn(|_| draw(&mut used, &mut rng));
                    let b: [Card; H] = std::array::from_fn(|_| draw(&mut used, &mut rng));
                    let board: [Card; 5] = std::array::from_fn(|_| draw(&mut used, &mut rng));
                    let buckets = cards.deal_buckets([&a, &b], &board);
                    let river = ducy_gto::omaha::showdown::RiverBoard::new(&board);
                    let sd = river.score(&a).cmp(&river.score(&b)) as i8 as f64;
                    let big = config.big_blind as f64;
                    let (a_button, a_btn_lines, b_bb_lines) = lines(&tree, &bp, &buckets, sd, deep);
                    let swapped = [buckets[1], buckets[0]];
                    let (b_button, b_btn_lines, a_bb_lines) =
                        lines(&tree, &bp, &swapped, -sd, deep);
                    let (a_button, b_button) = (a_button / big, b_button / big);
                    for (hand, seat, net, l) in [
                        (&a, 0u8, a_button, a_btn_lines),
                        (&b, 1, -a_button, b_bb_lines),
                        (&a, 1, -b_button, a_bb_lines),
                        (&b, 0, b_button, b_btn_lines),
                    ] {
                        out.extend_from_slice(hand);
                        out.push(seat);
                        out.push(0);
                        out.extend_from_slice(&(net as f32).to_le_bytes());
                        // To big blinds, except the big blind's chance of facing a raise.
                        for (k, x) in l.into_iter().enumerate() {
                            let chance = seat == 1 && k == 1;
                            let x = if x.is_nan() || chance {
                                x
                            } else {
                                x / big as f32
                            };
                            more.extend_from_slice(&x.to_le_bytes());
                        }
                    }
                }
                (out, more)
            })
            .collect();
        for (r, m) in results {
            extra.write_all(&m).expect("write lines");
            for rec in r.chunks_exact(RECORD) {
                let v = f32::from_le_bytes(rec[8..12].try_into().unwrap()) as f64;
                sum[rec[6] as usize] += v;
            }
            done += (r.len() / (4 * RECORD)) as u64;
            file.write_all(&r).expect("write results");
        }
        let secs = start.elapsed().as_secs_f64();
        eprintln!(
            "[{secs:>7.0}s] {done} deals, {:.0} deals/s ({:.0} hands played/s); button {:+.3} BB/hand",
            done as f64 / secs,
            2.0 * done as f64 / secs,
            sum[0] / (2 * done) as f64
        );
    }
    file.flush().expect("flush");
    extra.flush().expect("flush");
    let secs = start.elapsed().as_secs_f64();
    println!(
        "{done} deals ({} hands played) in {secs:.0}s: {:.0} hands played/s; button {:+.3} BB/hand",
        2 * done,
        2.0 * done as f64 / secs,
        sum[0] / (2 * done) as f64
    );
}

/// One dealt hand's results: from the button, from the big blind, and
/// which half of the deals it's in.
#[derive(Clone, Debug)]
struct Hand {
    cards: [Card; H],
    button: f64,
    big_blind: f64,
    half: usize,
}

impl Hand {
    fn both(&self) -> f64 {
        (self.button + self.big_blind) / 2.0
    }
}

fn read_results(path: &str) -> Vec<Hand> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .read_to_end(&mut bytes)
        .expect("read results");
    let net = |r: &[u8]| f32::from_le_bytes(r[8..12].try_into().unwrap()) as f64;
    bytes
        .chunks_exact(4 * RECORD)
        .enumerate()
        .flat_map(|(d, deal)| {
            let r: Vec<&[u8]> = deal.chunks_exact(RECORD).collect();
            let cards = |x: &[u8]| -> [Card; H] { x[..H].try_into().unwrap() };
            debug_assert_eq!(r[0][..H], r[2][..H]);
            [
                Hand {
                    cards: cards(r[0]),
                    button: net(r[0]),
                    big_blind: net(r[2]),
                    half: d % 2,
                },
                Hand {
                    cards: cards(r[1]),
                    button: net(r[3]),
                    big_blind: net(r[1]),
                    half: d % 2,
                },
            ]
        })
        .collect()
}

/// Per hand: its qualities and the raw ranking inputs.
const EXTRA: usize = 3; // playability, equity, blueprint preflop
const NQ: usize = Qualities::NAMES.len();

struct Scored {
    q: Vec<[f64; NQ]>,
    hand_built: Vec<f64>,
    playability: Vec<f64>,
    equity: Vec<f64>,
    preflop: Vec<f64>,
}

/// The blueprint's preflop score of a bucket: first-in raise frequency, and
/// the big blind's 3-bet and continue frequencies against a raise.
fn preflop_scores(cards: &PloAbstraction, bp: &Blueprint, tree: &BettingTree) -> Vec<f64> {
    let root = &tree.nodes[0];
    let raise_at = |n: &ducy_gto::holdem::hunl::Node| {
        n.actions
            .iter()
            .position(|a| matches!(a, HunlAction::Raise(_) | HunlAction::Bet(_)))
    };
    let open = root.children[raise_at(root).expect("a raise first in")];
    let on = &tree.nodes[open as usize];
    (0..cards.bucket_count(0) as u16)
        .map(|b| {
            let first = bp.probs(0, b);
            let raise: f64 = root
                .actions
                .iter()
                .zip(&first)
                .filter(|(a, _)| matches!(a, HunlAction::Raise(_) | HunlAction::Bet(_)))
                .map(|(_, p)| p)
                .sum();
            let facing = bp.probs(open, b);
            let mut three = 0.0;
            let mut cont = 0.0;
            for (a, p) in on.actions.iter().zip(&facing) {
                match a {
                    HunlAction::Fold => {}
                    HunlAction::Raise(_) | HunlAction::Bet(_) => {
                        three += p;
                        cont += p;
                    }
                    _ => cont += p,
                }
            }
            raise + three + cont
        })
        .collect()
}

fn compute_scores(
    hands: &[Hand],
    cards: &PloAbstraction,
    preflop: &[f64],
    boards: &NutBoards,
    nut_samples: usize,
    equity_samples: usize,
) -> Scored {
    let rows: Vec<([f64; NQ], [f64; EXTRA + 1])> = hands
        .par_iter()
        .enumerate()
        .map(|(i, h)| {
            let start = (i.wrapping_mul(7919)) % boards.len();
            let q = Qualities::of(&h.cards, boards, nut_samples, start);
            let mut rng = Rng::for_iteration(99, i as u64);
            let eq = boards.equity(&h.cards, equity_samples, start + 1, &mut rng);
            let pf = preflop[cards.preflop_bucket(&h.cards) as usize];
            (
                q.vector(),
                [hand_built_score(&q), playability(&h.cards), eq, pf],
            )
        })
        .collect();
    Scored {
        q: rows.iter().map(|r| r.0).collect(),
        hand_built: rows.iter().map(|r| r.1[0]).collect(),
        playability: rows.iter().map(|r| r.1[1]).collect(),
        equity: rows.iter().map(|r| r.1[2]).collect(),
        preflop: rows.iter().map(|r| r.1[3]).collect(),
    }
}

fn save_scores(path: &str, s: &Scored, key: &str) {
    let mut out = key.as_bytes().to_vec();
    out.push(b'\n');
    for i in 0..s.q.len() {
        for v in s.q[i].iter().chain([
            &s.hand_built[i],
            &s.playability[i],
            &s.equity[i],
            &s.preflop[i],
        ]) {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    std::fs::write(path, out).expect("write the scores cache");
}

fn load_scores(path: &str, key: &str, n: usize) -> Option<Scored> {
    let bytes = std::fs::read(path).ok()?;
    let nl = bytes.iter().position(|&b| b == b'\n')?;
    if &bytes[..nl] != key.as_bytes() {
        return None;
    }
    let body = &bytes[nl + 1..];
    let w = NQ + EXTRA + 1;
    if body.len() != n * w * 8 {
        return None;
    }
    let vals: Vec<f64> = body
        .chunks_exact(8)
        .map(|c| f64::from_le_bytes(c.try_into().unwrap()))
        .collect();
    let row = |i: usize| &vals[i * w..(i + 1) * w];
    Some(Scored {
        q: (0..n).map(|i| row(i)[..NQ].try_into().unwrap()).collect(),
        hand_built: (0..n).map(|i| row(i)[NQ]).collect(),
        playability: (0..n).map(|i| row(i)[NQ + 1]).collect(),
        equity: (0..n).map(|i| row(i)[NQ + 2]).collect(),
        preflop: (0..n).map(|i| row(i)[NQ + 3]).collect(),
    })
}

/// Least squares with an intercept: the weights, their standard errors,
/// and predictions for `predict`.
struct Fit {
    weights: Vec<f64>,
    errors: Vec<f64>,
}

fn least_squares(xs: &[&[f64]], ys: &[f64]) -> Fit {
    let k = xs[0].len() + 1;
    let mut a = vec![vec![0.0; k]; k];
    let mut b = vec![0.0; k];
    let row = |x: &[f64]| -> Vec<f64> { std::iter::once(1.0).chain(x.iter().copied()).collect() };
    for (x, &y) in xs.iter().zip(ys) {
        let r = row(x);
        for i in 0..k {
            b[i] += r[i] * y;
            for j in 0..k {
                a[i][j] += r[i] * r[j];
            }
        }
    }
    // A tiny ridge keeps collinear qualities solvable.
    for (i, r) in a.iter_mut().enumerate().skip(1) {
        r[i] += 1e-6 * xs.len() as f64;
    }
    let inv = invert(a);
    let weights: Vec<f64> = (0..k)
        .map(|i| (0..k).map(|j| inv[i][j] * b[j]).sum())
        .collect();
    let mut sse = 0.0;
    for (x, &y) in xs.iter().zip(ys) {
        let r = row(x);
        let p: f64 = r.iter().zip(&weights).map(|(a, b)| a * b).sum();
        sse += (y - p) * (y - p);
    }
    let sigma2 = sse / (xs.len() - k).max(1) as f64;
    let errors = (0..k).map(|i| (sigma2 * inv[i][i]).sqrt()).collect();
    Fit { weights, errors }
}

fn predict(f: &Fit, x: &[f64]) -> f64 {
    f.weights[0]
        + x.iter()
            .zip(&f.weights[1..])
            .map(|(a, b)| a * b)
            .sum::<f64>()
}

fn invert(mut a: Vec<Vec<f64>>) -> Vec<Vec<f64>> {
    let n = a.len();
    let mut inv: Vec<Vec<f64>> = (0..n)
        .map(|i| (0..n).map(|j| if i == j { 1.0 } else { 0.0 }).collect())
        .collect();
    for c in 0..n {
        let p = (c..n)
            .max_by(|&x, &y| a[x][c].abs().total_cmp(&a[y][c].abs()))
            .unwrap();
        a.swap(c, p);
        inv.swap(c, p);
        let d = a[c][c];
        for j in 0..n {
            a[c][j] /= d;
            inv[c][j] /= d;
        }
        for r in 0..n {
            if r != c {
                let f = a[r][c];
                if f != 0.0 {
                    for j in 0..n {
                        a[r][j] -= f * a[c][j];
                        inv[r][j] -= f * inv[c][j];
                    }
                }
            }
        }
    }
    inv
}

/// Mean and 95% half-width.
fn mean_ci(xs: impl Iterator<Item = f64>) -> (f64, f64) {
    let (mut n, mut s, mut s2) = (0.0, 0.0, 0.0);
    for x in xs {
        n += 1.0;
        s += x;
        s2 += x * x;
    }
    let m = s / n;
    let var = (s2 / n - m * m).max(0.0) * n / (n - 1.0).max(1.0);
    (m, 1.96 * (var / n).sqrt())
}

/// Ranks 0..n by score, ties broken by a hash of the index (for top-X%).
fn order(scores: &[f64]) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..scores.len()).collect();
    let tie = |i: usize| (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    idx.sort_unstable_by(|&a, &b| scores[b].total_cmp(&scores[a]).then(tie(a).cmp(&tie(b))));
    idx
}

/// Average ranks (ties share), for Spearman.
fn avg_ranks(xs: &[f64]) -> Vec<f64> {
    let mut idx: Vec<usize> = (0..xs.len()).collect();
    idx.sort_unstable_by(|&a, &b| xs[a].total_cmp(&xs[b]));
    let mut r = vec![0.0; xs.len()];
    let mut i = 0;
    while i < idx.len() {
        let mut j = i;
        while j + 1 < idx.len() && xs[idx[j + 1]] == xs[idx[i]] {
            j += 1;
        }
        let avg = (i + j) as f64 / 2.0;
        for &k in &idx[i..=j] {
            r[k] = avg;
        }
        i = j + 1;
    }
    r
}

fn pearson(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len() as f64;
    let (ma, mb) = (a.iter().sum::<f64>() / n, b.iter().sum::<f64>() / n);
    let (mut sab, mut saa, mut sbb) = (0.0, 0.0, 0.0);
    for (x, y) in a.iter().zip(b) {
        sab += (x - ma) * (y - mb);
        saa += (x - ma) * (x - ma);
        sbb += (y - mb) * (y - mb);
    }
    sab / (saa * sbb).sqrt()
}

const TOPS: [f64; 4] = [0.1, 0.2, 0.3, 0.5];

/// Quality groups for finding what a ranking misjudges.
type Group = (&'static str, Box<dyn Fn(&[f64; NQ]) -> bool>);

fn groups() -> Vec<Group> {
    let q = |name: &str| Qualities::NAMES.iter().position(|n| *n == name).unwrap();
    let (mid, high, aces, trips, junk, window, nut_suits, suited, low_suits, crowded, hc, jt, low) = (
        q("middle pairs (99-66)"),
        q("high pairs (QQ+)"),
        q("aces"),
        q("trips+"),
        q("junk combos"),
        q("best window"),
        q("nut suits"),
        q("suits (2+ cards)"),
        q("low-only suits"),
        q("crowded suits (4+)"),
        q("high cards"),
        q("JJ/TT pairs"),
        q("low pairs (55-22)"),
    );
    vec![
        ("aces", Box::new(move |x| x[aces] > 0.0)),
        (
            "kings or queens, no aces",
            Box::new(move |x| x[high] > 0.0 && x[aces] == 0.0),
        ),
        ("JJ/TT", Box::new(move |x| x[jt] > 0.0)),
        ("a middle pair (99-66)", Box::new(move |x| x[mid] > 0.0)),
        ("two middle pairs", Box::new(move |x| x[mid] >= 2.0)),
        ("a low pair (55-22)", Box::new(move |x| x[low] > 0.0)),
        ("trips or more", Box::new(move |x| x[trips] > 0.0)),
        (
            "no pair",
            Box::new(move |x| x[mid] + x[high] + x[jt] + x[low] + x[trips] == 0.0),
        ),
        ("5+ junk combos", Box::new(move |x| x[junk] >= 5.0)),
        ("no junk combos", Box::new(move |x| x[junk] == 0.0)),
        ("five-rank rundown", Box::new(move |x| x[window] >= 5.0)),
        (
            "nut suit, double-suited",
            Box::new(move |x| x[nut_suits] > 0.0 && x[suited] >= 2.0),
        ),
        ("no nut suit", Box::new(move |x| x[nut_suits] == 0.0)),
        (
            "low-only suit, no nut suit",
            Box::new(move |x| x[low_suits] > 0.0 && x[nut_suits] == 0.0),
        ),
        ("four of a suit", Box::new(move |x| x[crowded] > 0.0)),
        (
            "high cards (avg J+)",
            Box::new(move |x| x[hc] >= 9.0 / 12.0),
        ),
        ("low cards (avg 7-)", Box::new(move |x| x[hc] <= 5.0 / 12.0)),
    ]
}

struct Judge {
    label: String,
    hands: Vec<Hand>,
    scored: Scored,
}

fn hand_name(c: &[Card]) -> String {
    let mut s = c.to_vec();
    s.sort_unstable_by(|a, b| rank(*b).cmp(&rank(*a)).then(suit(*a).cmp(&suit(*b))));
    s.iter().map(|&c| to_string(c)).collect::<Vec<_>>().join("")
}

fn score(args: &[String]) {
    let o = options(args);
    setup_threads(&o);
    let (cards, bp, tree, _) = load(&o);
    let nut_samples = num(&o, "nut-samples", 1500) as usize;
    let equity_samples = num(&o, "equity-samples", 1500) as usize;
    let preflop = preflop_scores(&cards, &bp, &tree);
    let start = Instant::now();
    let boards = NutBoards::new(num(&o, "nut-boards", 8000) as usize, 11);
    eprintln!("[{:.0}s] nut boards ready", start.elapsed().as_secs_f64());
    let key = format!(
        "v3 nut {nut_samples}/{} equity {equity_samples} blueprint {}",
        boards.len(),
        one(&o, "blueprint").unwrap()
    );

    let mut judges = Vec::new();
    for spec in o.get("judge").expect("--judge LABEL=FILE[,FILE]") {
        let (label, files) = spec.split_once('=').expect("LABEL=FILE");
        let mut hands = Vec::new();
        let mut scored: Option<Scored> = None;
        for f in files.split(',') {
            let h = read_results(f);
            let cache = format!("{f}.q");
            let s = load_scores(&cache, &key, h.len()).unwrap_or_else(|| {
                let s = compute_scores(&h, &cards, &preflop, &boards, nut_samples, equity_samples);
                save_scores(&cache, &s, &key);
                s
            });
            eprintln!(
                "[{:.0}s] {label}: {f}: {} hands",
                start.elapsed().as_secs_f64(),
                h.len()
            );
            hands.extend(h);
            scored = Some(match scored {
                None => s,
                Some(mut all) => {
                    all.q.extend(s.q);
                    all.hand_built.extend(s.hand_built);
                    all.playability.extend(s.playability);
                    all.equity.extend(s.equity);
                    all.preflop.extend(s.preflop);
                    all
                }
            });
        }
        judges.push(Judge {
            label: label.to_string(),
            hands,
            scored: scored.expect("a results file"),
        });
    }

    let mut md = String::new();
    let _ = writeln!(
        md,
        "# PLO6 preflop rankings against played results (#369)\n"
    );
    let _ = writeln!(
        md,
        "Generated by `plo6_rankings score`. Nut hits over {nut_samples} sampled rivers per hand (pool of {}), equity against a random hand over {equity_samples} samples.\n",
        boards.len()
    );
    let names = [
        "1. ducy percentile",
        "2. hand-built",
        "3. nut hits",
        "4. equity vs random",
        "5. Ducybot preflop",
        "6. fitted (cross-fitted)",
    ];
    let mut coefficient_tables = Vec::new();
    let mut summary = Vec::new();
    for j in &judges {
        let n = j.hands.len();
        let both: Vec<f64> = j.hands.iter().map(Hand::both).collect();
        // The total nut share is the sum of its kinds: fit on the kinds.
        let xs: Vec<&[f64]> = j.scored.q.iter().map(|q| &q[1..]).collect();
        // Ranking 6: fit on one half, predict the other.
        let mut fitted = vec![0.0; n];
        for half in 0..2 {
            let train: Vec<usize> = (0..n).filter(|&i| j.hands[i].half != half).collect();
            let f = least_squares(
                &train.iter().map(|&i| xs[i]).collect::<Vec<_>>(),
                &train.iter().map(|&i| both[i]).collect::<Vec<_>>(),
            );
            for i in (0..n).filter(|&i| j.hands[i].half == half) {
                fitted[i] = predict(&f, xs[i]);
            }
        }
        let nuts: Vec<f64> = j.scored.q.iter().map(|q| q[0]).collect();
        let rankings: Vec<&[f64]> = vec![
            &j.scored.playability,
            &j.scored.hand_built,
            &nuts,
            &j.scored.equity,
            &j.scored.preflop,
            &fitted,
        ];
        let orders: Vec<Vec<usize>> = rankings.iter().map(|s| order(s)).collect();
        let (all_mean, all_ci) = mean_ci(both.iter().copied());
        let (btn_mean, _) = mean_ci(j.hands.iter().map(|h| h.button));
        let _ = writeln!(md, "## Judge: {}\n", j.label);
        let _ = writeln!(
            md,
            "{n} hands ({} deals, each played from both seats). Average hand: {all_mean:+.3} ± {all_ci:.3} BB (button {btn_mean:+.2}, big blind {:+.2}). Values are net big blinds per hand, the average of the hand's button and big blind results; ± is a 95% interval.\n",
            n / 2,
            -btn_mean
        );
        let _ = writeln!(md, "### Top hands by each ranking\n");
        let _ = writeln!(
            md,
            "| Ranking | Top 10% | Top 20% | Top 30% | Top 50% | Spearman |"
        );
        let _ = writeln!(md, "|---|---|---|---|---|---|");
        let ranks_both = avg_ranks(&both);
        let mut top10 = Vec::new();
        for (r, ord) in orders.iter().enumerate() {
            let mut row = format!("| {} |", names[r]);
            for &t in &TOPS {
                let k = (n as f64 * t) as usize;
                let (m, ci) = mean_ci(ord[..k].iter().map(|&i| both[i]));
                if t == 0.1 {
                    top10.push(m);
                }
                let _ = write!(row, " {m:+.3} ± {ci:.3} |");
            }
            let rho = pearson(&avg_ranks(rankings[r]), &ranks_both);
            let _ = write!(row, " {rho:.4} |");
            let _ = writeln!(md, "{row}");
        }
        summary.push((j.label.clone(), top10));

        // Paired differences against the best top-10% ranking.
        let best = (0..orders.len())
            .max_by(|&a, &b| {
                let k = n / 10;
                let m = |r: usize| orders[r][..k].iter().map(|&i| both[i]).sum::<f64>();
                m(a).total_cmp(&m(b))
            })
            .unwrap();
        let _ = writeln!(
            md,
            "\n### Difference from the best ({}), paired over the same hands\n",
            names[best]
        );
        let _ = writeln!(md, "| Ranking | Top 10% | Top 20% | Top 30% | Top 50% |");
        let _ = writeln!(md, "|---|---|---|---|---|");
        for (r, ord) in orders.iter().enumerate() {
            if r == best {
                continue;
            }
            let mut row = format!("| {} |", names[r]);
            for &t in &TOPS {
                let k = (n as f64 * t) as usize;
                let mut ind = vec![0i8; n];
                for &i in &ord[..k] {
                    ind[i] += 1;
                }
                for &i in &orders[best][..k] {
                    ind[i] -= 1;
                }
                let (m, ci) = mean_ci((0..n).map(|i| both[i] * ind[i] as f64 / t));
                let _ = write!(row, " {m:+.3} ± {ci:.3} |");
            }
            let _ = writeln!(md, "{row}");
        }

        let _ = writeln!(md, "\n### By seat (top 10% / 20% / 50%)\n");
        let _ = writeln!(
            md,
            "| Ranking | Button 10% | Button 20% | Button 50% | Big blind 10% | Big blind 20% | Big blind 50% |"
        );
        let _ = writeln!(md, "|---|---|---|---|---|---|---|");
        for (r, ord) in orders.iter().enumerate() {
            let mut row = format!("| {} |", names[r]);
            for seat in 0..2 {
                for t in [0.1, 0.2, 0.5] {
                    let k = (n as f64 * t) as usize;
                    let (m, ci) = mean_ci(ord[..k].iter().map(|&i| {
                        if seat == 0 {
                            j.hands[i].button
                        } else {
                            j.hands[i].big_blind
                        }
                    }));
                    let _ = write!(row, " {m:+.2} ± {ci:.2} |");
                }
            }
            let _ = writeln!(md, "{row}");
        }

        let _ = writeln!(md, "\n### By decile (1 = the ranking's best tenth)\n");
        let mut header = "| Ranking |".to_string();
        for d in 1..=10 {
            let _ = write!(header, " {d} |");
        }
        let _ = writeln!(md, "{header}\n|---|{}", "---|".repeat(10));
        for (r, ord) in orders.iter().enumerate() {
            let mut row = format!("| {} |", names[r]);
            for d in 0..10 {
                let (a, b) = (n * d / 10, n * (d + 1) / 10);
                let (m, _) = mean_ci(ord[a..b].iter().map(|&i| both[i]));
                let _ = write!(row, " {m:+.2} |");
            }
            let _ = writeln!(md, "{row}");
        }
        let (_, ci) = mean_ci(both[..n / 10].iter().copied());
        let _ = writeln!(md, "\nA decile's 95% interval is about ± {ci:.2} BB.\n");

        // Misjudged groups: each hand's predicted value is the judge's mean
        // over hands in the same fiftieth of the ranking.
        let _ = writeln!(md, "### What each ranking misjudges\n");
        let _ = writeln!(
            md,
            "For each group of hands: what it earns, and what each ranking implies it earns (the average result of hands the ranking puts in the same fiftieth). Positive: the ranking overrates the group.\n"
        );
        let gs = groups();
        let mut implied: Vec<Vec<f64>> = Vec::new();
        for ord in &orders {
            let mut v = vec![0.0; n];
            for b in 0..50 {
                let (lo, hi) = (n * b / 50, n * (b + 1) / 50);
                let m = ord[lo..hi].iter().map(|&i| both[i]).sum::<f64>() / (hi - lo).max(1) as f64;
                for &i in &ord[lo..hi] {
                    v[i] = m;
                }
            }
            implied.push(v);
        }
        let mut header = "| Group | Share | Earns |".to_string();
        for name in &names {
            let _ = write!(header, " {} |", name.split_once(". ").unwrap().1);
        }
        let _ = writeln!(md, "{header}\n|---|---|---|{}", "---|".repeat(names.len()));
        let mut worst: Vec<Vec<(f64, &str)>> = vec![Vec::new(); names.len()];
        for (g, test) in &gs {
            let members: Vec<usize> = (0..n).filter(|&i| test(&j.scored.q[i])).collect();
            if members.len() < 100 {
                continue;
            }
            let (earn, ci) = mean_ci(members.iter().map(|&i| both[i]));
            let mut row = format!(
                "| {g} | {:.1}% | {earn:+.3} ± {ci:.3} |",
                100.0 * members.len() as f64 / n as f64
            );
            for (r, v) in implied.iter().enumerate() {
                let p = members.iter().map(|&i| v[i]).sum::<f64>() / members.len() as f64;
                let _ = write!(row, " {:+.3} |", p - earn);
                worst[r].push((p - earn, g));
            }
            let _ = writeln!(md, "{row}");
        }
        let _ = writeln!(md, "\nMost misjudged, per ranking:\n");
        for (r, w) in worst.iter_mut().enumerate() {
            w.sort_by(|a, b| b.0.abs().total_cmp(&a.0.abs()));
            let list: Vec<String> = w
                .iter()
                .take(3)
                .map(|(d, g)| {
                    format!(
                        "{} {g} ({d:+.2} BB)",
                        if *d > 0.0 { "overrates" } else { "underrates" }
                    )
                })
                .collect();
            let _ = writeln!(md, "- {}: {}", names[r], list.join("; "));
        }

        // The best and worst hands by the fitted ranking, as examples.
        let ord = &orders[5];
        let ex: Vec<String> = ord[..8]
            .iter()
            .map(|&i| hand_name(&j.hands[i].cards))
            .collect();
        let worst_ex: Vec<String> = ord[n - 8..]
            .iter()
            .map(|&i| hand_name(&j.hands[i].cards))
            .collect();
        let _ = writeln!(
            md,
            "\nFitted ranking's top dealt hands: {}. Bottom: {}.\n",
            ex.join(", "),
            worst_ex.join(", ")
        );

        // What each quality is worth.
        let full = least_squares(&xs, &both);
        let mut table = Vec::new();
        for (qi, name) in Qualities::NAMES.iter().enumerate() {
            let col: Vec<f64> = j.scored.q.iter().map(|q| q[qi]).collect();
            let (m, _) = mean_ci(col.iter().copied());
            let sd = (col.iter().map(|x| (x - m) * (x - m)).sum::<f64>() / n as f64).sqrt();
            let r = pearson(&col, &both);
            let (_, sdy) = {
                let my = both.iter().sum::<f64>() / n as f64;
                (
                    my,
                    (both.iter().map(|y| (y - my) * (y - my)).sum::<f64>() / n as f64).sqrt(),
                )
            };
            let marginal = if sd > 0.0 { r * sdy } else { 0.0 };
            let marginal_ci = 1.96 * sdy / (n as f64).sqrt();
            table.push((
                name.to_string(),
                m,
                sd,
                if qi == 0 {
                    f64::NAN
                } else {
                    full.weights[qi] * sd
                },
                if qi == 0 {
                    f64::NAN
                } else {
                    1.96 * full.errors[qi] * sd
                },
                marginal,
                marginal_ci,
            ));
        }
        coefficient_tables.push((j.label.clone(), table));
    }

    // The qualities' value, side by side across judges.
    let _ = writeln!(md, "## What the qualities are worth\n");
    let _ = writeln!(
        md,
        "Per judge: **alone** is the change in a hand's result (BB) for one standard deviation more of the quality, ignoring the others; **together** is the same (BB per standard deviation) with all the qualities in one least-squares fit (the total nut share left out: it is the sum of its kinds). Qualities overlap (nut hits with suits and pairs), so together can differ in sign from alone.\n"
    );
    let mut header = "| Quality | Mean | SD |".to_string();
    let mut sep = "|---|---|---|".to_string();
    for (label, _) in &coefficient_tables {
        let _ = write!(
            header,
            " {label}: alone (per SD) | {label}: together (per SD) |"
        );
        sep.push_str("---|---|");
    }
    let _ = writeln!(md, "{header}\n{sep}");
    for qi in 0..NQ {
        let (name, m, sd, ..) = &coefficient_tables[0].1[qi];
        let mut row = format!("| {name} | {m:.3} | {sd:.3} |");
        for (_, t) in &coefficient_tables {
            let (_, _, _, w, wci, marg, mci) = &t[qi];
            let together = if w.is_nan() {
                "—".to_string()
            } else {
                format!("{w:+.3} ± {wci:.3}")
            };
            let _ = write!(row, " {marg:+.3} ± {mci:.3} | {together} |");
        }
        let _ = writeln!(md, "{row}");
    }
    let _ = writeln!(md, "\n## Top-10% summary\n");
    let mut header = "| Ranking |".to_string();
    for (label, _) in &summary {
        let _ = write!(header, " {label} |");
    }
    let _ = writeln!(md, "{header}\n|---|{}", "---|".repeat(summary.len()));
    for (r, name) in names.iter().enumerate() {
        let mut row = format!("| {name} |");
        for (_, t) in &summary {
            let _ = write!(row, " {:+.3} |", t[r]);
        }
        let _ = writeln!(md, "{row}");
    }
    let path = one(&o, "report").unwrap_or("report.md");
    std::fs::write(path, md).expect("write the report");
    println!("wrote {path} in {:.0}s", start.elapsed().as_secs_f64());
}

/// Each hand's lines (see [`lines`]): from the button and from the big
/// blind, in the order [`read_results`] gives the hands.
fn read_lines(path: &str) -> Vec<([f32; 6], [f32; 6])> {
    let bytes =
        std::fs::read(format!("{path}.lines")).unwrap_or_else(|e| panic!("{path}.lines: {e}"));
    let rec = |x: &[u8]| -> [f32; 6] {
        std::array::from_fn(|i| f32::from_le_bytes(x[4 * i..4 * i + 4].try_into().unwrap()))
    };
    bytes
        .chunks_exact(4 * LINE_RECORD)
        .flat_map(|deal| {
            let r: Vec<[f32; 6]> = deal.chunks_exact(LINE_RECORD).map(rec).collect();
            // A button, B big blind, A big blind, B button.
            [(r[0], r[2]), (r[3], r[1])]
        })
        .collect()
}

/// A hand's value when a score picks whether it plays and Ducybot picks
/// how: `play` keeps the blueprint's mix without folding, otherwise it
/// folds. Then Ducybot plays the rest. `p` are the blueprint's
/// probabilities at the decision, `v` the values after each action, `fold`
/// the fold's index.
fn chosen(play: bool, p: &[f64], v: &[f32], fold: usize) -> f64 {
    if !play {
        return v[fold] as f64;
    }
    let (mut num, mut den) = (0.0, 0.0);
    for (i, (&p, &v)) in p.iter().zip(v).enumerate() {
        if i != fold {
            num += p * v as f64;
            den += p;
        }
    }
    if den > 0.0 {
        num / den
    } else {
        // Ducybot always folds it: take the first other action.
        v[if fold == 0 { 1 } else { 0 }] as f64
    }
}

/// The score's cut-off for its top `share` of hands.
fn cutoff(scores: &[f64], share: f64) -> f64 {
    let mut s = scores.to_vec();
    let k = ((1.0 - share) * s.len() as f64) as usize;
    let k = k.min(s.len() - 1);
    *s.select_nth_unstable_by(k, |a, b| a.total_cmp(b)).1
}

/// Gain over Ducybot (BB per hand, the average of both seats) when `score`
/// picks the hands that play, at these shares, with a 95% interval.
#[allow(clippy::too_many_arguments)]
fn replay(
    score: &[f64],
    share: (f64, f64),
    hands: &[Hand],
    lines: &[([f32; 6], [f32; 6])],
    root_p: &[Vec<f64>],
    open_p: &[Vec<f64>],
    fold: (usize, usize),
    widths: (usize, usize),
) -> (f64, f64) {
    let (cb, cd) = (cutoff(score, share.0), cutoff(score, share.1));
    mean_ci((0..hands.len()).map(|i| {
        let (btn, bb) = &lines[i];
        let b = chosen(score[i] >= cb, &root_p[i], &btn[..widths.0], fold.0);
        let d = bb[0] as f64
            + bb[1] as f64 * chosen(score[i] >= cd, &open_p[i], &bb[2..2 + widths.1], fold.1);
        (b + d) / 2.0 - hands[i].both()
    }))
}

fn sweep(args: &[String]) {
    let o = options(args);
    setup_threads(&o);
    let (cards, bp, tree, _) = load(&o);
    let nut_samples = num(&o, "nut-samples", 1500) as usize;
    let equity_samples = num(&o, "equity-samples", 1500) as usize;
    let preflop = preflop_scores(&cards, &bp, &tree);
    let boards = NutBoards::new(num(&o, "nut-boards", 8000) as usize, 11);
    let key = format!(
        "v3 nut {nut_samples}/{} equity {equity_samples} blueprint {}",
        boards.len(),
        one(&o, "blueprint").unwrap()
    );
    let root = &tree.nodes[0];
    let open = root.children[raise_index(root)];
    let on = &tree.nodes[open as usize];
    let fold_at = |n: &ducy_gto::holdem::hunl::Node| {
        n.actions
            .iter()
            .position(|a| matches!(a, HunlAction::Fold))
            .expect("a fold")
    };
    let fold = (fold_at(root), fold_at(on));
    let widths = (root.actions.len(), on.actions.len());
    assert!(widths.0 <= LINES && widths.1 <= LINES);

    struct Data {
        hands: Vec<Hand>,
        lines: Vec<([f32; 6], [f32; 6])>,
        scored: Scored,
        root_p: Vec<Vec<f64>>,
        open_p: Vec<Vec<f64>>,
    }
    let data = |f: &str| {
        let hands = read_results(f);
        let cache = format!("{f}.q");
        let scored = load_scores(&cache, &key, hands.len()).unwrap_or_else(|| {
            let s = compute_scores(
                &hands,
                &cards,
                &preflop,
                &boards,
                nut_samples,
                equity_samples,
            );
            save_scores(&cache, &s, &key);
            s
        });
        let lines = read_lines(f);
        assert_eq!(lines.len(), hands.len());
        let buckets: Vec<u16> = hands
            .par_iter()
            .map(|h| cards.preflop_bucket(&h.cards))
            .collect();
        let root_p = buckets.iter().map(|&b| bp.probs(0, b)).collect();
        let open_p = buckets.iter().map(|&b| bp.probs(open, b)).collect();
        Data {
            hands,
            lines,
            scored,
            root_p,
            open_p,
        }
    };
    let main = data(one(&o, "results").expect("--results FILE"));
    // The lines rebuild each recorded result with Ducybot's own choices.
    let worst = (0..main.hands.len())
        .map(|i| {
            let (btn, bb) = &main.lines[i];
            let dot =
                |p: &[f64], v: &[f32]| p.iter().zip(v).map(|(p, &v)| p * v as f64).sum::<f64>();
            let b = dot(&main.root_p[i], &btn[..widths.0]);
            let d = bb[0] as f64 + bb[1] as f64 * dot(&main.open_p[i], &bb[2..2 + widths.1]);
            (b - main.hands[i].button)
                .abs()
                .max((d - main.hands[i].big_blind).abs())
        })
        .fold(0.0, f64::max);
    eprintln!("lines check: largest difference from the recorded results {worst:.5} BB");
    if worst >= 0.01 {
        for i in 0..4 {
            eprintln!(
                "hand {i}: button {:.3} big blind {:.3}; lines {:?} {:?}; root {:?} open {:?}",
                main.hands[i].button,
                main.hands[i].big_blind,
                main.lines[i].0,
                main.lines[i].1,
                main.root_p[i],
                main.open_p[i]
            );
        }
    }
    assert!(worst < 0.01, "the lines don't match the results");
    let confirm = one(&o, "confirm").map(data);

    // Ducybot's own shares: how often it doesn't fold first in, and facing
    // a raise in the big blind.
    let own = |d: &Data| {
        let n = d.hands.len() as f64;
        (
            d.root_p.iter().map(|p| 1.0 - p[fold.0]).sum::<f64>() / n,
            d.open_p.iter().map(|p| 1.0 - p[fold.1]).sum::<f64>() / n,
        )
    };
    let own_share = own(&main);
    let shares = [
        ("Ducybot's own", own_share),
        ("70% / 45%", (0.7, 0.45)),
        ("50% / 30%", (0.5, 0.3)),
    ];

    // Hand-built variants: weights for nut hits, high cards, the
    // middle-pair and junk penalties (the default is 3, 1, 0.3, 0.05).
    let qi = |name: &str| Qualities::NAMES.iter().position(|n| *n == name).unwrap();
    let (i_nuts, i_high, i_mid, i_junk) = (
        qi("nuts"),
        qi("high cards"),
        qi("middle pairs (99-66)"),
        qi("junk combos"),
    );
    let variant = |d: &Data, w: [f64; 4]| -> Vec<f64> {
        (0..d.hands.len())
            .map(|i| {
                let q = &d.scored.q[i];
                d.scored.hand_built[i] + (w[0] - 3.0) * q[i_nuts] + (w[1] - 1.0) * q[i_high]
                    - (w[2] - 0.3) * q[i_mid]
                    - (w[3] - 0.05) * q[i_junk]
            })
            .collect()
    };
    let named = |d: &Data| -> Vec<(String, Vec<f64>)> {
        vec![
            ("1. ducy percentile".into(), d.scored.playability.clone()),
            ("2. hand-built".into(), d.scored.hand_built.clone()),
            (
                "3. nut hits".into(),
                d.scored.q.iter().map(|q| q[i_nuts]).collect(),
            ),
            ("4. equity vs random".into(), d.scored.equity.clone()),
            ("5. Ducybot preflop".into(), d.scored.preflop.clone()),
        ]
    };
    let run = |d: &Data, s: &[f64], share: (f64, f64)| {
        replay(
            s, share, &d.hands, &d.lines, &d.root_p, &d.open_p, fold, widths,
        )
    };

    let mut md = String::new();
    let _ = writeln!(
        md,
        "## Replaying the same hands with other preflop choices\n"
    );
    let _ = writeln!(
        md,
        "Each ranking picks which hands play at the button's first decision and the big blind's against a raise, at a given share of hands; Ducybot decides how (its own mix without folding) and plays the rest of the hand. Values are exact on the same {} hands (every preflop line's value is recorded), so no importance weights are needed. Gain is BB per hand over Ducybot itself (both seats averaged), ± a 95% interval; the opponent is Ducybot and doesn't adapt. Ducybot's own shares: button plays {:.0}%, big blind continues against a raise {:.0}%.\n",
        main.hands.len(),
        100.0 * own_share.0,
        100.0 * own_share.1
    );
    let mut header = "| Ranking |".to_string();
    for (label, _) in &shares {
        let _ = write!(header, " {label} |");
    }
    let _ = writeln!(md, "{header}\n|---|{}", "---|".repeat(shares.len()));
    for (name, s) in named(&main) {
        let mut row = format!("| {name} |");
        for (_, share) in &shares {
            let (m, ci) = run(&main, &s, *share);
            let _ = write!(row, " {m:+.4} ± {ci:.4} |");
        }
        let _ = writeln!(md, "{row}");
    }

    // The weight grid, at Ducybot's own shares.
    let mut grid = Vec::new();
    for nut in [1.5, 3.0, 4.5, 6.0] {
        for high in [0.5, 1.0, 2.0] {
            for mid in [0.0, 0.3, 0.6] {
                for junk in [0.0, 0.05, 0.1] {
                    let w = [nut, high, mid, junk];
                    let (m, ci) = run(&main, &variant(&main, w), own_share);
                    grid.push((m, ci, w));
                }
            }
        }
    }
    grid.sort_by(|a, b| b.0.total_cmp(&a.0));
    let _ = writeln!(
        md,
        "\n### Hand-built weights swept ({} settings, Ducybot's own shares)\n\nWeights: nut hits, high cards, middle-pair penalty, junk-combo penalty (the hand-built default is 3 / 1 / 0.3 / 0.05).\n",
        grid.len()
    );
    let _ = writeln!(
        md,
        "| Nut hits | High cards | Middle pair | Junk | Gain |\n|---|---|---|---|---|"
    );
    let show = |md: &mut String, (m, ci, w): &(f64, f64, [f64; 4])| {
        let _ = writeln!(
            md,
            "| {} | {} | {} | {} | {m:+.4} ± {ci:.4} |",
            w[0], w[1], w[2], w[3]
        );
    };
    for g in grid.iter().take(8) {
        show(&mut md, g);
    }
    let _ = writeln!(md, "| … | | | | |");
    for g in grid
        .iter()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        show(&mut md, g);
    }
    // How each weight moves the gain, averaged over the rest of the grid.
    let _ = writeln!(md, "\nAverage gain over the grid by each weight's value:\n");
    for (k, label) in [
        "nut hits",
        "high cards",
        "middle-pair penalty",
        "junk penalty",
    ]
    .iter()
    .enumerate()
    {
        let mut values: Vec<f64> = grid.iter().map(|g| g.2[k]).collect();
        values.sort_by(|a, b| a.total_cmp(b));
        values.dedup();
        let parts: Vec<String> = values
            .iter()
            .map(|v| {
                let xs: Vec<f64> = grid.iter().filter(|g| g.2[k] == *v).map(|g| g.0).collect();
                format!("{v}: {:+.4}", xs.iter().sum::<f64>() / xs.len() as f64)
            })
            .collect();
        let _ = writeln!(md, "- {label}: {}", parts.join(", "));
    }

    if let Some(c) = &confirm {
        let _ = writeln!(
            md,
            "\n### Confirmed on fresh deals ({} hands, a different seed)\n\nThe best three settings picked above, the default, and the other rankings, at Ducybot's own shares and tighter.\n",
            c.hands.len()
        );
        let mut header = "| Ranking |".to_string();
        for (label, _) in &shares {
            let _ = write!(header, " {label} |");
        }
        let _ = writeln!(md, "{header}\n|---|{}", "---|".repeat(shares.len()));
        let mut rows: Vec<(String, Vec<f64>)> = grid
            .iter()
            .take(3)
            .map(|g| {
                let w = g.2;
                (
                    format!("hand-built {} / {} / {} / {}", w[0], w[1], w[2], w[3]),
                    variant(c, w),
                )
            })
            .collect();
        rows.extend(named(c));
        for (name, s) in rows {
            let mut row = format!("| {name} |");
            for (_, share) in &shares {
                let (m, ci) = run(c, &s, *share);
                let _ = write!(row, " {m:+.4} ± {ci:.4} |");
            }
            let _ = writeln!(md, "{row}");
        }
    }
    let path = one(&o, "report").unwrap_or("sweep.md");
    std::fs::write(path, md).expect("write the sweep");
    println!("wrote {path}");
}

/// One starting hand's value: `--hand "As Ks Ah Kh Qd Jc" --deals N`.
fn rollout(args: &[String]) {
    let o = options(args);
    let (cards, bp, tree, config) = load(&o);
    let bb = config.stack / config.big_blind;
    let stack = num(&o, "stack", bb);
    let deep = (stack != bb).then_some(stack * config.big_blind);
    let hole = ducy_gto::holdem::cards::parse(one(&o, "hand").expect("--hand")).expect("cards");
    assert_eq!(hole.len(), H, "six cards");
    let deals = num(&o, "deals", 20_000) as usize;
    let start = Instant::now();
    let v = fixed_hand_value(
        &cards,
        &bp,
        &tree,
        &config,
        &hole,
        deals,
        num(&o, "seed", 1),
        deep,
    );
    let show = |e: ducy_gto::omaha::showdown::Estimate| {
        format!("{:+.3} ± {:.3}", e.mean, 1.96 * e.std_error)
    };
    println!(
        "{} at {stack} BB over {deals} deals: {} BB/hand (button {}, big blind {}) in {:.1}s",
        hand_name(&hole),
        show(v.both),
        show(v.button),
        show(v.big_blind),
        start.elapsed().as_secs_f64()
    );
}
