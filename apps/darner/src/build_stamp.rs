//! The build number in the game window's title bar. A hand-made release (HEAD exactly on a
//! release tag) shows its tag, as the build name (`start_notice::BUILD`) always did. Any other
//! build shows the day it was built instead, so that it does not read as the day of the last
//! tag. `BUILD` itself stays the release tag plus the commits since (the update check, the
//! first-start marks, the F3 panel and the logs go by it). The date and the counts are
//! stamped by `build.rs` on every build of this crate.

/// What the title shows. On a release tag, the tag. Else `v2026.12.07.139-326`: the build
/// date, the commits made that day (three digits, 999 at most), and the commits since the last
/// release tag; the release tag's form `vYYYY.MM.DD.NN-n` with a longer day field. A count not
/// known (a build without git) is left out, with the field after it.
fn title_build(tag: &str, date: &str, today: &str, since: &str) -> String {
    if !tag.is_empty() {
        return tag.to_owned();
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut text = format!("v{}", date.replace('-', "."));
    if digits(today) {
        text.push_str(&format!(".{:03}", today.parse::<u32>().unwrap_or(0).min(999)));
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
            env!("DARNER_STAMP_TAG"),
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
    fn off_a_tag_the_title_follows_the_build_date() {
        assert_eq!(title_build("", "2026-12-07", "139", "326"), "v2026.12.07.139-326");
        assert_eq!(title_build("", "2026-12-07", "0", "326"), "v2026.12.07.000-326");
        assert_eq!(title_build("", "2026-01-02", "12", "7"), "v2026.01.02.012-7");
    }

    #[test]
    fn the_day_field_stops_at_999() {
        assert_eq!(title_build("", "2026-12-07", "1000", "5"), "v2026.12.07.999-5");
    }

    #[test]
    fn on_a_tag_the_tag_is_shown_as_it_is() {
        assert_eq!(title_build("v2026.12.04.01", "2026-12-07", "139", "0"), "v2026.12.04.01");
    }

    #[test]
    fn what_is_not_known_is_left_out() {
        assert_eq!(title_build("", "2026-12-07", "", ""), "v2026.12.07");
        assert_eq!(title_build("", "2026-12-07", "3", ""), "v2026.12.07.003");
        assert_eq!(title_build("", "2026-12-07", "", "326"), "v2026.12.07");
    }
}
