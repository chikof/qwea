//! Money, footprint estimates and the SQLite usage ledger.
//!
//! Prices and footprint coefficients are embedded TOML tables that an operator file can override.
//! Every request ends up as one [`UsageRecord`] row; [`Ledger::usage`] aggregates them.

mod backend;
mod footprint;
mod footprint_table;
mod ledger;
mod ledger_error;
mod nanodollars;
mod oauth;
mod price_table;
mod usage_record;

pub use backend::Backend;
pub use footprint::Footprint;
pub use footprint_table::FootprintTable;
pub use ledger::{Ledger, LedgerWriter};
pub use ledger_error::LedgerError;
pub use nanodollars::Nanodollars;
pub use oauth::{
    OAUTH_AUTHORIZE_URL, OAUTH_CLIENT_ID, OAUTH_LOCAL_REDIRECT_URI, OAUTH_REDIRECT_URI,
    OAUTH_SCOPES, OAUTH_SCOPES_ORG, OAUTH_TOKEN_URL, OAuthCredential, OAuthError, OAuthLogin,
    OAuthRedirect, OAuthStore, OAuthTokens, env_oauth_token, parse_callback, pkce_challenge,
};
pub use price_table::PriceTable;
pub use usage_record::{GroupBy, ParseGroupByError, UsageRecord, UsageRow};
