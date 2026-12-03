use crate::error::PlayError;

/// The poker game being played, which decides hole cards and showdown rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum Variant {
    /// Texas Hold'em: two hole cards, best five from any seven.
    Holdem,
    /// Omaha (high): `hole_cards` cards (4 for PLO, 5 for PLO5, 6 for PLO6);
    /// a hand uses exactly two of them and three from the board.
    Omaha {
        /// Hole cards per player, 4 to 6.
        hole_cards: u32,
    },
}

impl Variant {
    /// Hole cards dealt to each player.
    pub fn hole_cards(&self) -> usize {
        match self {
            Self::Holdem => 2,
            Self::Omaha { hole_cards } => *hole_cards as usize,
        }
    }
}

/// How much a player may bet or raise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum BettingStructure {
    /// Any amount up to the player's stack.
    NoLimit,
    /// Up to the size of the pot after calling.
    PotLimit,
}

/// What the house takes from each hand (see [`TableRules::rake`]): a share of
/// the pot, a fixed charge from each player dealt in ("time"), or both. The
/// default takes nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct Rake {
    /// The share of each pot, in hundredths of a percent (500 is 5%), taken
    /// in whole chips (rounded down) before the pot is paid. Chips that go
    /// back uncalled aren't raked. 0: no rake.
    pub percent: u32,
    /// The most rake one hand pays; 0: no cap.
    pub cap: u64,
    /// No rake on a hand that ends before the flop ("no flop, no drop").
    pub no_flop: bool,
    /// Time: what each player dealt in pays the house once the hand is
    /// over, from their stack (less if they have less). 0: none.
    pub time: u64,
    /// A shorter-handed hand pays a lower cap, as at the big sites: of the
    /// players dealt in, 2 pay a quarter of `cap`, 3 a half, 4 three
    /// quarters, and 5 or more all of it (see [`Rake::cap_for`]). The share
    /// of the pot (`percent`) is the same.
    pub by_players: bool,
}

impl Rake {
    /// The most `percent` can be: all of the pot.
    pub const ALL: u32 = 10_000;

    /// Whether it takes anything.
    pub fn is_none(&self) -> bool {
        self.percent == 0 && self.time == 0
    }

    /// The cap for a hand dealt to `players` (0: no cap): `cap`, or with
    /// [`Rake::by_players`] its quarters by how many were dealt in.
    pub fn cap_for(&self, players: usize) -> u64 {
        if !self.by_players || self.cap == 0 {
            return self.cap;
        }
        let quarters = match players {
            0..=2 => 1,
            3 => 2,
            4 => 3,
            _ => 4,
        };
        let cap = u128::from(self.cap) * quarters / 4;
        cap as u64
    }
}

/// The rules for a hand: game, betting structure and forced bets. Amounts are
/// whole chips.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TableRules {
    /// The game being played.
    pub variant: Variant,
    /// No-limit or pot-limit.
    pub structure: BettingStructure,
    /// Small blind, posted by the seat after the button (by the button when
    /// heads-up).
    pub small_blind: u64,
    /// Big blind. Also the minimum bet.
    pub big_blind: u64,
    /// Ante posted by every player before the blinds. It goes into the pot
    /// but doesn't count toward calling.
    pub ante: u64,
    /// A bomb pot: everyone posts the ante and nothing else, there's no
    /// preflop betting, and the hand starts on the flop. The big blind is
    /// still the minimum bet. Needs an ante.
    #[cfg_attr(feature = "serde", serde(default))]
    pub bomb_pot: bool,
    /// Two boards from the flop on (double board), dealt from the cards after
    /// the first: each pot is split between the best hand on each board,
    /// as when running it twice. Needs a dealer that shows the engine every
    /// card (a [`crate::Deal`]).
    #[cfg_attr(feature = "serde", serde(default))]
    pub double_board: bool,
    /// The smallest chip in play. Every bet and raise is a whole number of
    /// them (an all-in excepted), and a split pot's odd chips go out in this
    /// size, one at a time from the first winner left of the button. Blinds
    /// and antes can be any amount. 1 when every amount is allowed.
    #[cfg_attr(feature = "serde", serde(default = "one_chip"))]
    pub chip: u64,
    /// What the house takes from each hand; none by default.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Rake::is_none")
    )]
    pub rake: Rake,
}

#[cfg(feature = "serde")]
fn one_chip() -> u64 {
    1
}

impl TableRules {
    /// No-limit Hold'em with the given blinds and no ante.
    pub fn no_limit_holdem(small_blind: u64, big_blind: u64) -> Self {
        Self {
            variant: Variant::Holdem,
            structure: BettingStructure::NoLimit,
            small_blind,
            big_blind,
            ante: 0,
            bomb_pot: false,
            double_board: false,
            chip: 1,
            rake: Rake::default(),
        }
    }

    /// Pot-limit Omaha with four hole cards, the given blinds and no ante.
    pub fn pot_limit_omaha(small_blind: u64, big_blind: u64) -> Self {
        Self {
            variant: Variant::Omaha { hole_cards: 4 },
            structure: BettingStructure::PotLimit,
            small_blind,
            big_blind,
            ante: 0,
            bomb_pot: false,
            double_board: false,
            chip: 1,
            rake: Rake::default(),
        }
    }

    /// The same rules where the house takes `rake` from each hand (see
    /// [`Rake`]).
    pub fn with_rake(mut self, rake: Rake) -> Self {
        self.rake = rake;
        self
    }

    /// The same rules where every bet is a whole number of `chip` (see
    /// [`TableRules::chip`]).
    pub fn with_chip(mut self, chip: u64) -> Self {
        self.chip = chip;
        self
    }

    /// Rounds a bet or raise up to a whole number of chips.
    pub fn chip_up(&self, amount: u64) -> u64 {
        amount.div_ceil(self.chip.max(1)) * self.chip.max(1)
    }

    /// Rounds a bet or raise down to a whole number of chips.
    pub fn chip_down(&self, amount: u64) -> u64 {
        amount / self.chip.max(1) * self.chip.max(1)
    }

    /// The same rules as a bomb pot (see [`TableRules::bomb_pot`]) with this
    /// ante, on two boards when `double_board`.
    pub fn bomb_pot(mut self, ante: u64, double_board: bool) -> Self {
        self.ante = ante;
        self.bomb_pot = true;
        self.double_board = double_board;
        self
    }

    /// The same rules with an ante.
    pub fn with_ante(mut self, ante: u64) -> Self {
        self.ante = ante;
        self
    }

    /// The same rules with a different variant, e.g. PLO5.
    pub fn with_variant(mut self, variant: Variant) -> Self {
        self.variant = variant;
        self
    }

    /// The same rules with a different betting structure.
    pub fn with_structure(mut self, structure: BettingStructure) -> Self {
        self.structure = structure;
        self
    }

    /// Whether a table can play these rules: the error a table would refuse
    /// them with, if any (see [`crate::Table::set_rules`]).
    pub fn validate(&self) -> Result<(), PlayError> {
        if self.small_blind == 0
            || self.big_blind == 0
            || self.small_blind > self.big_blind
            || self.chip == 0
        {
            return Err(PlayError::InvalidBlinds);
        }
        if (self.bomb_pot && self.ante == 0) || self.rake.percent > Rake::ALL {
            return Err(PlayError::InvalidSetup);
        }
        if let Variant::Omaha { hole_cards } = self.variant {
            if !(4..=6).contains(&hole_cards) {
                return Err(PlayError::InvalidDeal);
            }
        }
        Ok(())
    }
}
