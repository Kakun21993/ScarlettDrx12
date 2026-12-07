//! The build number in the game window's title bar. The build name (`start_notice::BUILD`:
//! the last release tag and the commits since) names a release for the update check and the
//! first-start marks, so it stays as it is; the title shows the day the program was built
//! instead, so that it does not read as the day of the last tag. The date and the counts are
//! stamped by `build.rs` on every build of this crate.

/// `v2026.12.07.03-326`: the build date, the commits made that day (two digits, 99 at most), and the
/// commits since the last release tag; as the release tag's form `vYYYY.MM.DD.NN-n`. A count
/// not known (a build without git) is left out, with the field before it.
fn title_build(date: &str, today: &str, since: &str) -> String {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut text = format!("v{}", date.replace('-', "."));
    if digits(today) {
        text.push_str(&format!(".{:02}", today.parse::<u32>().unwrap_or(0).min(99)));
        if digits(since) {
            text.push_str(&format!("-{since}"));
        }
    }
    text
}

/// Tells the host what to show in the title bar. Call once at the start.
pub(crate) fn install() {
    // A build named by hand (`DARNER_BUILD_NAME`) keeps its name.
    if env!("DARNER_STAMP_NAMED").is_empty() {
        darner_hle::start_notice::set_title_build(title_build(
            env!("DARNER_STAMP_DATE"),
            env!("DARNER_STAMP_TODAY"),
            env!("DARNER_STAMP_SINCE"),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::title_build;

    #[test]
    fn the_title_follows_the_release_tags_form() {
        assert_eq!(title_build("2026-12-07", "3", "326"), "v2026.12.07.03-326");
        assert_eq!(title_build("2026-12-07", "0", "326"), "v2026.12.07.00-326");
        assert_eq!(title_build("2026-01-02", "12", "7"), "v2026.01.02.12-7");
        assert_eq!(title_build("2026-12-07", "139", "326"), "v2026.12.07.99-326");
    }

    #[test]
    fn what_is_not_known_is_left_out() {
        assert_eq!(title_build("2026-12-07", "", ""), "v2026.12.07");
        assert_eq!(title_build("2026-12-07", "3", ""), "v2026.12.07.03");
        assert_eq!(title_build("2026-12-07", "", "326"), "v2026.12.07");
    }
}
