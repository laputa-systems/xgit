use crate::ranges::Cases;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Cases that ran and succeeded. A skip or a known breakage is never a pass.
    pub passed: Cases,
    pub failed: Cases,
    pub skipped: Cases,
    pub known_breakage: Cases,
    /// The number of cases in the trailing plan; absent when the script died.
    pub plan: Option<u32>,
}

pub fn parse(output: &str) -> Report {
    let mut report = Report::default();
    for line in output.lines() {
        if let Some(plan) = line.strip_prefix("1..") {
            let digits = plan.split(' ').next().unwrap_or_default();
            report.plan = digits.parse().ok();
            continue;
        }
        let (ok, rest) = if let Some(rest) = line.strip_prefix("ok ") {
            (true, rest)
        } else if let Some(rest) = line.strip_prefix("not ok ") {
            (false, rest)
        } else {
            continue;
        };
        let (number, title) = rest.split_once(' ').unwrap_or((rest, ""));
        let Ok(number) = number.parse::<u32>() else {
            continue;
        };
        let bucket = if title.starts_with("# skip") {
            &mut report.skipped
        } else if title.contains("# TODO known breakage") {
            &mut report.known_breakage
        } else if ok {
            &mut report.passed
        } else {
            &mut report.failed
        };
        bucket.insert(number);
    }
    // A repeated number is ambiguous output, so a failure outranks a pass.
    for number in report.failed.iter().chain(&report.skipped) {
        report.passed.remove(number);
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_passes_from_skips_breakage_and_failures() {
        let report = parse(
            "ok 1 - setup\nnot ok 2 - broken\n#\tgit foo\nok 3 # skip needs gpg (missing GPG)\n\
             not ok 4 - later # TODO known breakage\nok 5 - fixed # TODO known breakage vanished\n1..5\n",
        );
        assert_eq!(report.passed, Cases::from([1]));
        assert_eq!(report.failed, Cases::from([2]));
        assert_eq!(report.skipped, Cases::from([3]));
        assert_eq!(report.known_breakage, Cases::from([4, 5]));
        assert_eq!(report.plan, Some(5));
    }

    #[test]
    fn a_script_that_dies_has_no_plan() {
        assert_eq!(parse("ok 1 - setup\nerror: bug in the test script\n").plan, None);
        assert_eq!(parse("1..0 # SKIP no perl\n").plan, Some(0));
    }

    #[test]
    fn a_duplicated_number_that_failed_once_is_not_a_pass() {
        assert!(parse("ok 1 - a\nnot ok 1 - b\n1..1\n").passed.is_empty());
    }
}
