pub mod autocommit;
pub mod bisect;
pub mod branches;
pub mod eol;
pub mod failure;
pub mod git_engine;
pub mod in_progress;
pub mod libgit2;
pub mod mutations;
pub mod netops;
pub(crate) mod paths;
pub mod types;

#[cfg(test)]
mod tests;

pub mod checkpoints;
#[cfg(test)]
mod in_progress_tests;
pub mod merge;
#[cfg(test)]
mod merge_tests;
#[cfg(test)]
mod net_tests;
pub mod pushed;
pub mod rebase;
#[cfg(test)]
mod rebase_tests;
pub mod stash;
#[cfg(test)]
mod stash_tests;

#[cfg(test)]
mod bisect_tests;
#[cfg(test)]
mod checkpoint_tests;
#[cfg(test)]
mod eol_tests;
pub mod signing;
pub mod stats;
#[cfg(test)]
mod stats_tests;
#[cfg(test)]
mod submodule_tests;
pub mod submodules;
pub mod trash;
