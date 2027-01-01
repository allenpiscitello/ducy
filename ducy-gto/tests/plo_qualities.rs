use ducy_gto::{
    holdem::cards::parse,
    omaha::qualities::{NutBoards, Qualities, hand_built_score, junk_pair, shape},
};

fn hand(s: &str) -> Vec<u8> {
    parse(s).expect("cards")
}

#[test]
fn aces_and_kings_double_suited_make_the_nuts_often() {
    let boards = NutBoards::new(3000, 5);
    let strong = Qualities::of(&hand("As Ks Ah Kh Qd Jc"), &boards, 2000, 0);
    let junk = Qualities::of(&hand("2c 7d 3h 8s 4c 9d"), &boards, 2000, 0);
    assert!(strong.hits.nuts > 0.15, "{:?}", strong.hits);
    assert!(
        strong.hits.nuts > 2.0 * junk.hits.nuts,
        "{:?} {:?}",
        strong.hits,
        junk.hits
    );
    // Nut flushes need the ace of the suit.
    assert!(strong.hits.nut_flush > 0.05);
    assert!(junk.hits.nut_flush < 0.01);
    let by_kind = strong.hits.nut_flush + strong.hits.nut_straight + strong.hits.nut_set;
    assert!(by_kind <= strong.hits.nuts + 1e-9);
    let s = strong.shape;
    assert_eq!((s.high_pairs, s.nut_suits, s.suited, s.junk), (2, 2, 2, 0));
    assert!(s.aces && s.double_suited() && !s.triple_suited());
    assert!(hand_built_score(&strong) > hand_built_score(&junk) + 1.0);
    let mut rng = ducy_gto::Rng::new(3);
    let strong_eq = boards.equity(&hand("As Ks Ah Kh Qd Jc"), 2000, 0, &mut rng);
    let junk_eq = boards.equity(&hand("2c 7d 3h 8s 4c 9d"), 2000, 0, &mut rng);
    assert!(strong_eq > 0.55 && junk_eq < 0.5, "{strong_eq} {junk_eq}");
}

#[test]
fn junk_holdings_are_counted() {
    assert!(junk_pair(0, 20)); // 2-7: too far apart
    assert!(junk_pair(4, 12)); // 3-5: low straights only
    assert!(!junk_pair(24, 28)); // 8-9
    assert!(!junk_pair(0, 48)); // A-2: the ace
    assert!(!junk_pair(0, 1)); // a pair
    // 2-7, 2-3, 2-8 and 3-8 of the fifteen; the king and queen rescue theirs.
    assert_eq!(shape(&hand("2c 7d 3h 8s Kc Qd")).junk, 4);
    assert_eq!(shape(&hand("Tc 9d 8h 7s Jc Qd")).junk, 0);
}

#[test]
fn pairs_are_banded_and_middle_pairs_flagged() {
    let s = shape(&hand("9s 9h 6c 6d 2s 3h"));
    assert_eq!((s.middle_pairs, s.high_pairs, s.low_pairs), (2, 0, 0));
    let s = shape(&hand("Qs Qh Jc Jd 5s 5h"));
    assert_eq!(
        (s.high_pairs, s.jt_pairs, s.low_pairs, s.middle_pairs),
        (1, 1, 1, 0)
    );
    let s = shape(&hand("7s 7h 7c Ad Kd 2h"));
    assert_eq!((s.trips, s.middle_pairs), (1, 0));
}

#[test]
fn connectedness_and_suits() {
    let s = shape(&hand("Ts 9s 8h 7h 6c 5d"));
    assert_eq!((s.longest_run, s.best_window), (6, 5));
    // Every straight from 2-6 to 9-K has two of its ranks.
    assert_eq!(s.straights, 8);
    assert_eq!((s.low_suits, s.nut_suits), (1, 0));
    let s = shape(&hand("As 2s 3s 4s Kd 5h"));
    assert_eq!((s.longest_run, s.crowded, s.nut_suits), (5, 1, 1));
}
