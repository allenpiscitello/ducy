//! Measures real-time river solving for heads-up PLO against the blueprint
//! (#132):
//!
//!     cargo run --release -p ducy-gto --example plo_river -- \
//!         --cards plo-cards.bin --blueprint plo-blueprint.bin --spots 300
//!
//! The game has as many hole cards as the abstraction (six for PLO6, #203).
//!
//! Options: `--bb N` (the blueprint's depth, default 100), `--spots N`
//! (river spots, default 300), `--iterations N` and `--hands N` (the solve's
//! settings, default 200 and 256), `--exploiter N` (hands in the
//! exploiter's range, default 1024; 0 for the solve's own sample of the
//! opponent's range).
//! `--no-gadget` solves without the safety gadget.
//!
//! River spots come from the blueprint playing itself on its tree until
//! the river. At each one, for each player as the bot, the bot's range is
//! sampled as it samples it when playing (its own hand first), and it
//! plays either the blueprint's river strategy or the solved one. A best
//! response to each, by the other player holding a fresh, larger sample of
//! their range, measures how exploitable it is on this river. The paired
//! difference, solved minus blueprint, is the change solving makes, in
//! mbb/hand with a 95% interval across spots. Negative means solving is
//! harder to exploit.
//!
//! `--menus A;B;…` solves every spot once per river menu (#381), each
//! written as `parse_menu` reads it (`0.1,0.25,0.5,0.75,1/0.5,1/1`), or
//! `lean` for the blueprint's. The menu is the bot's; the opponent keeps
//! the blueprint's, as in play, unless the menu starts `both:`. The best
//! response is measured two ways: in
//! the menu's own tree (the exploiter may use every size the menu has), and
//! held to the blueprint's sizes, which is the same opponent for every
//! menu, so those numbers compare menus directly (an opponent's other
//! sizes get a re-solve in play).

use std::time::Instant;

use ducy_gto::{
    Game, Rng, Turn,
    holdem::{
        blueprint::Blueprint,
        cards::{Card, mask},
        hunl::{Hunl, HunlConfig},
    },
    omaha::{
        abstraction::PloAbstraction,
        river::{
            PloRiverSolver, PloRiverSolving, best_response_value, best_response_value_within,
            menu_actions, parse_menu, sample_range,
        },
    },
};

fn arg(name: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn num(name: &str, default: usize) -> usize {
    arg(name).map_or(default, |v| v.replace('_', "").parse().expect(name))
}

fn mean_ci(x: &[f64]) -> (f64, f64) {
    let n = x.len().max(2) as f64;
    let m = x.iter().sum::<f64>() / n;
    let v = x.iter().map(|y| (y - m).powi(2)).sum::<f64>() / (n - 1.0);
    (m, 1.96 * (v / n).sqrt())
}

fn main() {
    let cards = PloAbstraction::load(&std::fs::read(arg("--cards").expect("--cards")).unwrap())
        .expect("a PLO abstraction");
    match cards.config.hole_cards {
        4 => run::<4>(cards),
        5 => run::<5>(cards),
        _ => run::<6>(cards),
    }
}

fn run<const H: usize>(cards: PloAbstraction) {
    let bb = num("--bb", 100) as u64;
    let config = HunlConfig::pot_limit_omaha_lean(bb);
    let game = Hunl::<_, H>::with_cards(config.clone(), Some(&cards));
    let bytes = std::fs::read(arg("--blueprint").expect("--blueprint")).unwrap();
    let blueprint = Blueprint::load(&bytes, &game, &cards).expect("a blueprint for this game");
    let spots = num("--spots", 300);
    let iterations = num("--iterations", 200);
    let hands = num("--hands", 256);
    let exploiter = num("--exploiter", 1024);
    // `--no-gadget`: solve the sampled ranges' own equilibrium instead.
    let gadget = !std::env::args().any(|a| a == "--no-gadget");
    let specs: Vec<String> = arg("--menus")
        .unwrap_or_else(|| "lean".into())
        .split(';')
        .map(|s| s.trim().to_string())
        .collect();
    // (solving, whether the opponent gets the menu too).
    let solvings: Vec<(PloRiverSolving, bool)> = specs
        .iter()
        .map(|s| {
            let solving = PloRiverSolving::new(iterations);
            let (both, s) = match s.strip_prefix("both:") {
                Some(rest) => (true, rest),
                None => (false, s.as_str()),
            };
            if s == "lean" {
                (solving, both)
            } else {
                (solving.with_menu(parse_menu(s).expect("--menus")), both)
            }
        })
        .collect();
    let k = solvings.len();
    let mbb = |chips: f64| chips / config.big_blind as f64 * 1000.0;

    /// Per menu: best response vs the blueprint and vs the solve, in the
    /// menu's own tree and held to the blueprint's sizes; solve times; tree
    /// sizes.
    #[derive(Default)]
    struct Row {
        plain: Vec<f64>,
        solved: Vec<f64>,
        plain_lean: Vec<f64>,
        solved_lean: Vec<f64>,
        times: Vec<f64>,
        nodes: Vec<f64>,
    }
    let mut rows: Vec<Row> = (0..k).map(|_| Row::default()).collect();

    let mut rng = Rng::new(17);
    let mut found = 0;
    while found < spots {
        // Play the blueprint on its tree to a river decision.
        let mut s = game.sample_chance(&game.root(), &mut rng);
        let mut steps = Vec::new();
        let river_root = loop {
            match game.turn(&s) {
                Turn::Player(p) => {
                    let node = s.node;
                    let b = game.betting(&s);
                    if b.street == 3 {
                        break Some(node);
                    }
                    let probs = blueprint.probs(node, s.buckets[p][b.street]);
                    let a = rng.sample(&probs);
                    steps.push((node, a));
                    s = game.apply(&s, a);
                }
                _ => break None,
            }
        };
        let Some(bp_root) = river_root else { continue };
        found += 1;
        let board = s.board;
        let root = game.tree.nodes[bp_root as usize].betting.clone();
        for (bot, &hole) in s.hole.iter().enumerate() {
            let mut sample = |player: usize, blocked: u64, first: Option<&[Card]>, n: usize| {
                sample_range(
                    &cards, &blueprint, &game.tree, &steps, player, &board, blocked, n, first,
                    &mut rng,
                )
            };
            let mine = sample(bot, 0, Some(&hole[..]), hands);
            let theirs = sample(1 - bot, mask(&hole), None, hands);
            let fresh = sample(1 - bot, 0, None, exploiter.max(1));
            // `--exploiter 0`: the exploiter holds the solve's own sample
            // (in-sample, to tell sampling error from the solve's).
            let fresh = if exploiter == 0 {
                theirs.clone()
            } else {
                fresh
            };
            let ranges = if bot == 0 {
                [mine.clone(), theirs]
            } else {
                [theirs, mine.clone()]
            };
            for ((solving, both), row) in solvings.iter().zip(&mut rows) {
                let mut c = solving.configs(&config, bot);
                if *both {
                    c[1 - bot] = c[bot].clone();
                }
                let t = Instant::now();
                let mut solver =
                    PloRiverSolver::for_configs(&board, &root, [&c[0], &c[1]], &[], ranges.clone());
                let reference =
                    solver.blueprint_strategy(&cards, &board, &blueprint, &game.tree, bp_root);
                let target = solver.best_response(1 - bot, &reference);
                if gadget {
                    solver.set_gadget(1 - bot, target);
                }
                solver.run(solving.iterations, None);
                row.times.push(t.elapsed().as_secs_f64());
                let tree = &solver.tree;
                row.nodes.push(tree.nodes.len() as f64);
                let average = solver.average();
                let lean = menu_actions(tree, &config);
                let value = |strategy, allowed| {
                    mbb(best_response_value_within(
                        tree,
                        &board,
                        1 - bot,
                        &mine,
                        strategy,
                        &fresh,
                        allowed,
                    ))
                };
                row.plain.push(mbb(best_response_value(
                    tree,
                    &board,
                    1 - bot,
                    &mine,
                    &reference,
                    &fresh,
                )));
                row.solved.push(value(&average, None));
                row.plain_lean.push(value(&reference, Some(&lean[..])));
                row.solved_lean.push(value(&average, Some(&lean[..])));
            }
        }
    }
    println!(
        "{spots} river spots, both players as the bot ({} solves per menu of {iterations} iterations, {hands} hands per range; exploiter {exploiter} hands)",
        rows[0].times.len()
    );
    let diff = |a: &[f64], b: &[f64]| -> Vec<f64> { a.iter().zip(b).map(|(x, y)| x - y).collect() };
    for (spec, row) in specs.iter().zip(&rows) {
        let (p, pci) = mean_ci(&row.plain);
        let (q, qci) = mean_ci(&row.solved);
        let (d, dci) = mean_ci(&diff(&row.solved, &row.plain));
        let (ql, qlci) = mean_ci(&row.solved_lean);
        let (dl, dlci) = mean_ci(&diff(&row.solved_lean, &row.plain_lean));
        let (vf, vfci) = mean_ci(&diff(&row.solved_lean, &rows[0].solved_lean));
        let mut times = row.times.clone();
        times.sort_by(f64::total_cmp);
        let mean_t = times.iter().sum::<f64>() / times.len() as f64;
        let nodes = row.nodes.iter().sum::<f64>() / row.nodes.len() as f64;
        println!("menu {spec} ({nodes:.0} nodes on average)");
        println!(
            "  own tree:    blueprint {p:.0} ± {pci:.0}, solved {q:.0} ± {qci:.0}, change {d:+.0} ± {dci:.0} mbb/hand"
        );
        println!(
            "  lean sizes:  solved {ql:.0} ± {qlci:.0}, change from blueprint {dl:+.0} ± {dlci:.0}, vs first menu {vf:+.0} ± {vfci:.0} mbb/hand"
        );
        println!(
            "  solve time:  mean {:.0} ms, median {:.0} ms, slowest {:.0} ms (one core)",
            mean_t * 1e3,
            times[times.len() / 2] * 1e3,
            times[times.len() - 1] * 1e3
        );
    }
}
