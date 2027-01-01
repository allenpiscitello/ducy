//! Heads-up pot-limit Omaha: the parts of the GTO pipeline that differ from
//! Hold'em. The abstract game itself is [`crate::holdem::hunl::Hunl`] with
//! four hole cards ([`crate::holdem::hunl::HuPlo`]), or six for PLO6, and a
//! pot-limit menu.
//!
//! - [`showdown`]: fast Omaha showdowns and sampled equity.
//! - [`abstraction`]: the feature-based card abstraction, for four to six
//!   hole cards.
//! - [`bot`]: `PloGtoBot`, which plays a trained blueprint.
//! - [`river`]: real-time river solving (four hole cards).
//! - [`qualities`]: qualities of a starting hand (nut hits, connectedness,
//!   junk holdings, pairs, suits) for testing hand rankings.
//! - [`selfplay`]: a blueprint playing itself, valued exactly over its
//!   mixed strategies; a starting hand's value in big blinds.

pub mod abstraction;
pub mod bot;
pub mod qualities;
pub mod river;
pub mod selfplay;
pub mod showdown;
