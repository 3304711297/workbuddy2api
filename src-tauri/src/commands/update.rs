//! 应用更新：被动检测（GitHub API 比对分支 commit）+ 交接式自动更新。

mod check;
mod github;
mod handoff;
mod state;
#[cfg(test)]
mod tests_check;
#[cfg(test)]
mod tests_handoff;

pub use self::check::*;
pub use self::handoff::*;
pub use self::state::*;
