//! A report card for a six-handed pot-limit Omaha bot (#370), four, five or
//! six hole cards, written as markdown:
//!
//!     cargo run --release -p ducy-gto --example plo_report -- \
//!         --bot plo6 --hole 6 --cards cards.bin --equity equity.bin \
//!         --solve solve.bin [--realize realize.bin] \
//!         --opponents 'doug_poker;mw@blueprint.bin:cards.bin' \
//!         [--field-deals 10000] [--opp-deals 4000] [--probe-hands 3000] \
//!         [--probe-streets flop,river] [--suite 40] [--suite-samples 4] \
//!         [--seed 1] [--threads N] [--name NAME] --out report.md
//!
//! Bots: a personality id (`doug_poker`), `plo6[@SOLVE]` (the `sixmax_plo`
//! preflop solve with Doug Poker's postflop, as `sixmax_match`; needs
//! `--cards`, `--equity` and `--solve` or `@SOLVE`) or `mw@BLUEPRINT:CARDS`
//! (a `train_sixmax` blueprint to the river). Every table is 100 BB deep,
//! blinds 1/2.
//!
//! The card, section by section (`sixmax::judge` and `sixmax::plo_suite`
//! have the details):
//!
//! 1. **GTO field**: the bot against five drawn from two copies of itself
//!    and a loose, a tight, an aggressive and a passive copy, seat-rotated
//!    duplicate (each deal from all six seats), bb/100 with 95% intervals
//!    overall, by position and by the street hands ended on.
//! 2. **Best-response probe**: a multiway local best response at one seat,
//!    on the probed streets; its gain over the bot is the leak.
//! 3. **Known opponents**: the bot against five of each `--opponents` bot.
//! 4. **Spot suite**: the share of reference spots the bot gets right.
//!
//! A section with a size of 0 is skipped. Wall times are in the report.

use std::{cell::RefCell, collections::HashMap, fmt::Write as _, sync::Arc, thread, time::Instant};

use ducy_bots::personality::Personality;
use ducy_gto::{
    holdem::hunl::Buckets,
    omaha::abstraction::PloAbstraction,
    sixmax::{
        bot::{PreflopStrategy, SixMaxBot},
        equity::PreflopEquity,
        judge::{
            self, MatchSize, MatchSummary, POSITIONS, ProbeConfig, ProbeSummary, STREETS, Skewed,
            Style, Table,
        },
        multiway_bot::{MultiwayBot, MultiwayPlayer},
        plo_suite,
        preflop::PreflopGame,
        realize::Realization,
        solver::PreflopSolver,
    },
};
use ducy_play::{Bot, TableRules, Variant};
use judge::Make;

#[derive(Default)]
struct Opts {
    bot: String,
    name: Option<String>,
    hole: usize,
    cards: Option<String>,
    equity: Option<String>,
    solve: Option<String>,
    realize: Option<String>,
    opponents: Vec<String>,
    field_deals: u64,
    opp_deals: u64,
    probe_hands: u64,
    probe: ProbeConfig,
    suite: usize,
    suite_samples: usize,
    seed: u64,
    threads: usize,
    out: Option<String>,
}

/// Builds bots from specs, loading each file once.
struct Builder<'a> {
    o: &'a Opts,
    plo: RefCell<Option<Arc<PloAbstraction>>>,
    plo6: RefCell<HashMap<String, Arc<PreflopStrategy>>>,
    mw: RefCell<HashMap<String, Arc<MultiwayPlayer>>>,
}

fn read(f: &str) -> Vec<u8> {
    std::fs::read(f).unwrap_or_else(|e| panic!("read {f}: {e}"))
}

impl Builder<'_> {
    fn cards(&self) -> Arc<PloAbstraction> {
        self.plo
            .borrow_mut()
            .get_or_insert_with(|| {
                let c =
                    PloAbstraction::load(&read(self.o.cards.as_ref().expect("plo6 needs --cards")))
                        .expect("a PLO abstraction");
                assert_eq!(
                    c.config.hole_cards, self.o.hole,
                    "--cards is for another game"
                );
                Arc::new(c)
            })
            .clone()
    }

    fn build(&self, spec: &str) -> Make {
        let (kind, file) = match spec.split_once('@') {
            Some((k, f)) => (k, Some(f.to_string())),
            None => (spec, None),
        };
        match kind {
            "plo6" => {
                let solve = file
                    .or_else(|| self.o.solve.clone())
                    .expect("plo6 needs --solve");
                let cards = self.cards();
                let strategy = self
                    .plo6
                    .borrow_mut()
                    .entry(solve.clone())
                    .or_insert_with(|| {
                        let eq = PreflopEquity::from_bytes(&read(
                            self.o.equity.as_ref().expect("plo6 needs --equity"),
                        ))
                        .expect("equity table");
                        let realize = self.o.realize.as_ref().map_or_else(
                            || Realization::uniform(cards.bucket_count(0)),
                            |p| Realization::from_bytes(&read(p)).expect("realization table"),
                        );
                        let game = PreflopGame::pot_limit(100, realize);
                        let solver = PreflopSolver::new(&game, &eq, 1);
                        solver
                            .load(&read(&solve))
                            .expect("a sixmax_plo solve for these buckets");
                        Arc::new(PreflopStrategy::from_solver(&game, &solver))
                    })
                    .clone();
                Arc::new(move |s| {
                    Box::new(
                        SixMaxBot::new(strategy.clone(), Personality::DougPoker.bot(Some(s)), s)
                            .with_plo_buckets(cards.clone()),
                    ) as Box<dyn Bot>
                })
            }
            "mw" => {
                let spec = file.expect("mw@<blueprint>:<cards>");
                let player = self
                    .mw
                    .borrow_mut()
                    .entry(spec.clone())
                    .or_insert_with(|| {
                        let (bp, cards) = spec.rsplit_once(':').expect("mw@<blueprint>:<cards>");
                        let p = MultiwayPlayer::load(&read(bp), &read(cards))
                            .unwrap_or_else(|e| panic!("{bp}: {e}"));
                        assert_eq!(p.hole_cards, self.o.hole, "{bp} is for another game");
                        Arc::new(p)
                    })
                    .clone();
                Arc::new(move |s| Box::new(MultiwayBot::new(player.clone(), s)) as Box<dyn Bot>)
            }
            id => {
                let p = Personality::from_name(id).unwrap_or_else(|| panic!("unknown bot {id}"));
                Arc::new(move |s| Box::new(p.bot(Some(s))) as Box<dyn Bot>)
            }
        }
    }
}

/// A spec shortened for the report: the file's folder and name.
fn label(spec: &str) -> String {
    match spec.split_once('@') {
        Some((k, f)) => {
            let f = f.rsplit_once(':').map_or(f, |(bp, _)| bp);
            let parts: Vec<&str> = f.rsplit('/').take(2).collect();
            format!(
                "{k}@{}",
                parts.into_iter().rev().collect::<Vec<_>>().join("/")
            )
        }
        None => spec.to_string(),
    }
}

fn parse() -> Opts {
    let mut o = Opts {
        hole: 6,
        field_deals: 10_000,
        opp_deals: 4_000,
        probe_hands: 3_000,
        suite: 40,
        suite_samples: 4,
        seed: 1,
        threads: thread::available_parallelism().map_or(4, |n| n.get()),
        ..Opts::default()
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut v = || it.next().unwrap_or_else(|| panic!("{flag} needs a value"));
        match flag.as_str() {
            "--bot" => o.bot = v(),
            "--name" => o.name = Some(v()),
            "--hole" => o.hole = v().parse().expect("--hole"),
            "--cards" => o.cards = Some(v()),
            "--equity" => o.equity = Some(v()),
            "--solve" => o.solve = Some(v()),
            "--realize" => o.realize = Some(v()),
            "--opponents" => {
                o.opponents = v()
                    .split(';')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            }
            "--field-deals" => o.field_deals = v().parse().expect("--field-deals"),
            "--opp-deals" => o.opp_deals = v().parse().expect("--opp-deals"),
            "--probe-hands" => o.probe_hands = v().parse().expect("--probe-hands"),
            "--probe-streets" => {
                let s = v();
                o.probe.streets = std::array::from_fn(|i| s.split(',').any(|x| x == STREETS[i]));
            }
            "--particles" => o.probe.particles = v().parse().expect("--particles"),
            "--rollouts" => o.probe.rollouts = v().parse().expect("--rollouts"),
            "--suite" => o.suite = v().parse().expect("--suite"),
            "--suite-samples" => o.suite_samples = v().parse().expect("--suite-samples"),
            "--seed" => o.seed = v().parse().expect("--seed"),
            "--threads" => o.threads = v().parse().expect("--threads"),
            "--out" => o.out = Some(v()),
            f => panic!("unknown option {f}"),
        }
    }
    assert!(!o.bot.is_empty(), "--bot SPEC");
    assert!((4..=6).contains(&o.hole), "--hole 4, 5 or 6");
    o
}

fn rate_row(out: &mut String, label: &str, s: &MatchSummary) {
    let _ = write!(out, "| {label} | {} |", s.overall.show());
    for r in &s.by_position {
        let _ = write!(out, " {} |", r.show());
    }
    out.push('\n');
}

fn match_section(out: &mut String, s: &MatchSummary, secs: f64) {
    let _ = writeln!(
        out,
        "{} deals × 6 seats ({} hands), {:.0} s.\n",
        s.deals,
        s.deals * 6,
        secs
    );
    let _ = write!(out, "| | all |");
    for p in POSITIONS {
        let _ = write!(out, " {p} |");
    }
    let _ = write!(out, "\n|---|---|");
    for _ in POSITIONS {
        out.push_str("---|");
    }
    out.push('\n');
    rate_row(out, "bb/100", s);
    let _ = writeln!(
        out,
        "\nSeat-rotated interval ±{:.1}; the same hands counted one per deal: ±{:.1} (×{:.2} the width, so about {:.1}× the hands for the same interval without the rotation).\n",
        s.overall.ci,
        s.unrotated.ci,
        s.unrotated.ci / s.overall.ci.max(1e-9),
        (s.unrotated.ci / s.overall.ci.max(1e-9)).powi(2)
    );
    let _ = writeln!(
        out,
        "By the last street dealt (bb/100; parts of the total; hands all-in earlier are dealt out and count as river):\n"
    );
    let _ = write!(out, "| | all |");
    for p in POSITIONS {
        let _ = write!(out, " {p} |");
    }
    let _ = write!(out, "\n|---|---|");
    for _ in POSITIONS {
        out.push_str("---|");
    }
    out.push('\n');
    for (k, st) in STREETS.iter().enumerate() {
        let _ = write!(out, "| {st} | {} |", s.by_street[k].show());
        for row in &s.by_position_street {
            let _ = write!(out, " {:+.1} |", row[k]);
        }
        out.push('\n');
    }
    let _ = write!(out, "\nVPIP / PFR (%): ");
    let cells: Vec<String> = (0..POSITIONS.len())
        .map(|p| format!("{} {:.0}/{:.0}", POSITIONS[p], s.vpip[p], s.pfr[p]))
        .collect();
    let _ = writeln!(
        out,
        "{}. Refused actions: {}.\n",
        cells.join(", "),
        s.fallbacks
    );
}

fn main() {
    let o = parse();
    let started = Instant::now();
    let rules = TableRules::pot_limit_omaha(1, 2).with_variant(Variant::Omaha {
        hole_cards: o.hole as u32,
    });
    let table = Table { rules, stack: 200 };
    let b = Builder {
        o: &o,
        plo: RefCell::default(),
        plo6: RefCell::default(),
        mw: RefCell::default(),
    };
    let bot = b.build(&o.bot);
    let name = o.name.clone().unwrap_or_else(|| label(&o.bot));
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Report card: {name} (PLO{}, six-handed, 100 BB)\n",
        o.hole
    );
    let _ = writeln!(
        out,
        "Bot `{}`; seed {}; {} threads. Intervals are 95%.\n",
        label(&o.bot),
        o.seed,
        o.threads
    );
    let mut summary: Vec<String> = Vec::new();

    if o.field_deals > 0 {
        let t = Instant::now();
        let mut field: Vec<Make> = vec![bot.clone(), bot.clone()];
        for s in Style::ALL {
            field.push(Skewed::make(bot.clone(), s));
        }
        let size = MatchSize {
            deals: o.field_deals,
            seed: o.seed,
            threads: o.threads,
        };
        let s = MatchSummary::of(&judge::play_match(&bot, &field, table, size), 2);
        let secs = t.elapsed().as_secs_f64();
        let _ = writeln!(out, "## 1. GTO field\n");
        let _ = writeln!(
            out,
            "Against five of: itself twice, and itself loose, tight, aggressive and passive ({:.0}% of the probability moved at every decision).\n",
            judge::SKEW * 100.0
        );
        match_section(&mut out, &s, secs);
        summary.push(format!("GTO field {} bb/100", s.overall.show()));
        eprintln!("field done in {secs:.0} s: {}", s.overall.show());
    }

    if o.probe_hands > 0 {
        let t = Instant::now();
        let hands = judge::probe(
            &bot,
            table,
            o.probe_hands,
            o.seed ^ 0x9b0be,
            o.threads,
            o.probe,
        );
        let s = ProbeSummary::of(&hands, 2);
        let secs = t.elapsed().as_secs_f64();
        let streets: Vec<&str> = (0..4)
            .filter(|&i| o.probe.streets[i])
            .map(|i| STREETS[i])
            .collect();
        let _ = writeln!(out, "## 2. Best-response probe\n");
        let _ = writeln!(
            out,
            "{} hands, six copies of the bot, one seat (each position in turn) a local best response on the {} ({} sampled hands per opponent, {} + {} rollouts per action; menu fold, check/call, half pot, pot, the bot's own). {:.0} s.\n",
            s.hands,
            streets.join(" and "),
            o.probe.particles,
            o.probe.rollouts,
            o.probe.rollouts,
            secs
        );
        let _ = writeln!(
            out,
            "| | estimated gain, bb/100 | decisions | probe changed the bot's action |"
        );
        let _ = writeln!(out, "|---|---|---|---|");
        let _ = writeln!(
            out,
            "| all | {} | {} | |",
            s.gain.show(),
            s.decisions.iter().sum::<usize>()
        );
        for (k, st) in STREETS.iter().enumerate() {
            if o.probe.streets[k] {
                let _ = writeln!(
                    out,
                    "| {st} | {} | {} | {:.0}% |",
                    s.gain_by_street[k].show(),
                    s.decisions[k],
                    s.changed[k]
                );
            }
        }
        let _ = write!(out, "\nBy position (bb/100 at that position): ");
        let cells: Vec<String> = (0..POSITIONS.len())
            .map(|p| format!("{} {}", POSITIONS[p], s.gain_by_position[p].show()))
            .collect();
        let _ = writeln!(out, "{}.\n", cells.join(", "));
        let _ = writeln!(
            out,
            "Played: the probe seat's chips minus the bot's on the same deals and seeds, {} bb/100 (nothing estimated, much noisier). The estimated gain rests on the probe's rough model of the opponents' hands; where the played result doesn't bear it out, trust the played result.\n",
            s.played.show()
        );
        summary.push(format!("probe gain {} bb/100", s.gain.show()));
        eprintln!("probe done in {secs:.0} s: {}", s.gain.show());
    }

    if o.opp_deals > 0 && !o.opponents.is_empty() {
        let _ = writeln!(out, "## 3. Known opponents\n");
        for spec in &o.opponents {
            let t = Instant::now();
            let opp = b.build(spec);
            let size = MatchSize {
                deals: o.opp_deals,
                seed: o.seed ^ 0x0990,
                threads: o.threads,
            };
            let s = MatchSummary::of(&judge::play_match(&bot, &[opp], table, size), 2);
            let secs = t.elapsed().as_secs_f64();
            let _ = writeln!(out, "### Against five of `{}`\n", label(spec));
            match_section(&mut out, &s, secs);
            summary.push(format!("vs {} {} bb/100", label(spec), s.overall.show()));
            eprintln!("vs {spec} done in {secs:.0} s: {}", s.overall.show());
        }
    }

    if o.suite > 0 {
        let t = Instant::now();
        // The same spots for every bot and seed of a game.
        let spots = plo_suite::generate(o.hole, o.suite, 0x5a17);
        let scores = plo_suite::score_bot(&bot, &spots, o.suite_samples, o.seed);
        let secs = t.elapsed().as_secs_f64();
        let _ = writeln!(out, "## 4. Spot sanity suite\n");
        let _ = writeln!(
            out,
            "{} spots ({} per family), each asked {} times; share of answers right. {:.0} s.\n",
            spots.len(),
            o.suite,
            o.suite_samples,
            secs
        );
        let _ = writeln!(out, "| family | right play | right | never right, e.g. |");
        let _ = writeln!(out, "|---|---|---|---|");
        let mut all = 0.0;
        for f in &scores {
            all += f.right;
            let _ = writeln!(
                out,
                "| {} | {} | {:.0}% | {} |",
                f.family.name(),
                f.family.right().name(),
                100.0 * f.right,
                f.wrong_examples.join(", ")
            );
        }
        let all = 100.0 * all / scores.len().max(1) as f64;
        let _ = writeln!(out, "| **all (mean of families)** | | **{all:.0}%** | |\n");
        summary.push(format!("spots {all:.0}% right"));
        eprintln!("suite done in {secs:.0} s: {all:.0}%");
    }

    let _ = writeln!(
        out,
        "---\nSummary: {}. Wall time {:.0} s.",
        summary.join("; "),
        started.elapsed().as_secs_f64()
    );
    match &o.out {
        Some(path) => std::fs::write(path, &out).unwrap_or_else(|e| panic!("write {path}: {e}")),
        None => print!("{out}"),
    }
}
