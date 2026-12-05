//! Which pipelines the preload window builds before the game starts.
//!
//! Today the window always passes `--all`: every pipeline an earlier run created (77k to 89k),
//! most of them cheap, about 6 % of them carrying about 70 % of the compile time. The early
//! plus slow set (`--used`, ~7.5k pipelines) took 28 to 31 min on an 8-core PC (3 runs, one
//! near-cold); `--all` 47 min, one reporter's run on a Ryzen 7 8845HS (#128); not measured on
//! our PC.
//!
//! `DARNER_PRELOAD_EARLY_FIRST=1` (default off): the window passes `--used` instead, so the
//! game can start after the early set. The rest is not made up front; the game makes what it
//! meets when it first draws with it, as it does for any pipeline no preload covered.
//! `darner preload --all` (or an `--all` run from a shell) still builds everything.
//! Without an early list (`early-pipelines.txt`, written by earlier runs) `--used` would build
//! nothing, so the window keeps `--all` then. The mark of a finished preload is written as
//! before: it means "the preload this start asked for is done", not "every pipeline is made".

/// The switch. Read here, not in a hot path: it only picks the preload's argument.
pub(crate) const SWITCH: &str = "DARNER_PRELOAD_EARLY_FIRST";

/// Whether the switch is on (`1`).
pub(crate) fn early_first_asked() -> bool {
    std::env::var_os(SWITCH).is_some_and(|v| v == "1")
}

/// The preload argument for the window: `--used` when early-first is asked for and an early
/// list exists, else `--all` (what the window always passed).
pub(crate) fn argument(early_first: bool, early_list_recorded: bool) -> &'static str {
    if early_first && early_list_recorded { "--used" } else { "--all" }
}

/// The argument for this start: reads the switch and the early list.
pub(crate) fn current_argument() -> &'static str {
    let asked = early_first_asked();
    // Only looked at when asked for: a read error counts as no list, so `--all` stays.
    let recorded = asked && crate::warm::used_pipelines_recorded().unwrap_or(false);
    let arg = argument(asked, recorded);
    if asked {
        println!(
            "{SWITCH}=1: preloading with {arg}{}",
            if arg == "--used" { " (the rest is made while playing)" } else { " (no list of early pipelines yet)" }
        );
    }
    arg
}

#[cfg(test)]
mod tests {
    use super::argument;

    #[test]
    fn off_is_all_whatever_the_list() {
        assert_eq!(argument(false, false), "--all");
        assert_eq!(argument(false, true), "--all");
    }

    #[test]
    fn on_with_a_list_builds_only_the_used_set() {
        assert_eq!(argument(true, true), "--used");
    }

    #[test]
    fn on_without_a_list_keeps_all_since_used_would_build_nothing() {
        assert_eq!(argument(true, false), "--all");
    }
}
