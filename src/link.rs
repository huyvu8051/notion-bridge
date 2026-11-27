//! One calendar bound to one Notion database, with the credentials for both.
//!
//! This is the unit the bridge works in. Before it existed, every one of
//! these was a process-wide environment variable, which is why the bridge
//! could serve exactly one of each.

use crate::caldav::CaldavConfig;
use crate::ports::{Error, Result};

#[derive(Clone, Debug)]
pub struct Link {
    pub calendar: CaldavConfig,
    /// The Notion integration token for this link. Per link rather than per
    /// process: with OAuth, each account grants its own.
    pub notion_token: String,
    /// The page the Notion database is created under, if it does not exist.
    pub notion_parent_page: String,
}

impl Link {
    /// The calendar's collection path, which is this link's identity --
    /// `sync_cursor`, `event_link` and `notion_target` are all keyed by it.
    pub fn calendar_uri(&self) -> &str {
        &self.calendar.collection
    }
}

/// The single link the bridge has always run as, read from the environment.
///
/// Kept because it is what the deployed bridge uses today, and changing the
/// configuration source and the tenancy model in one step would mean a
/// failure in either looks like a failure in the other. When links come from
/// the portal's database this becomes the fallback for a bridge running on
/// its own.
pub fn from_env() -> Result<Vec<Link>> {
    let calendar = CaldavConfig::from_env()?;
    let notion_token = std::env::var("NOTION_TOKEN")
        .map_err(|_| Error::Transport("NOTION_TOKEN is not set".into()))?;
    let notion_parent_page = std::env::var("NOTION_PARENT_PAGE_ID").map_err(|_| {
        Error::Transport(
            "NOTION_PARENT_PAGE_ID is not set (the page the database is created under)".into(),
        )
    })?;
    Ok(vec![Link {
        calendar,
        notion_token,
        notion_parent_page,
    }])
}
