//! Render terminal jobs from CI review's API projection. This runs from the
//! default branch with no checkout of the PR and no Cargo dependencies.
use std::{
    env,
    io::{self, Read},
    process::Command,
};

#[derive(Debug)]
struct Job<'a> {
    workflow: &'a str,
    name: &'a str,
    result: &'a str,
    url: &'a str,
    id: &'a str,
    unassigned: bool,
    packages: bool,
}

impl<'a> Job<'a> {
    fn parse(row: &'a str) -> Option<Self> {
        let fields = row.split('\t').collect::<Vec<_>>();
        let &[workflow, name, "completed", result, url, id, runner, steps, failed_step] =
            fields.as_slice()
        else {
            return None;
        };
        if !matches!(
            result,
            "failure" | "timed_out" | "startup_failure" | "action_required" | "cancelled"
        ) || id.is_empty()
            || !id.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        Some(Self {
            workflow,
            name,
            result,
            url,
            id,
            unassigned: result == "cancelled" && runner == "0" && steps == "0",
            packages: failed_step
                .split_whitespace()
                .take(2)
                .eq(["Run", "scripts/ci-apt-install.sh"]),
        })
    }

    fn summary_check(&self) -> bool {
        self.workflow == "Build" && matches!(self.name, "Build passed" | "build (macos-15)")
    }

    fn description(&self, log: &str) -> &str {
        if self.unassigned {
            "cancelled before runner assignment"
        } else if self.packages
            && (self.result == "timed_out"
                || log
                    .lines()
                    .any(|line| line == "Process completed with exit code 124."))
        {
            "Ubuntu package setup timed out"
        } else if self.packages {
            "Ubuntu package setup failed"
        } else if log.lines().any(|line| line.starts_with("failed test: ")) {
            "Rust test failed"
        } else {
            self.result
        }
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn render(input: &str, mut failure_log: impl FnMut(&str) -> String) -> String {
    let (checks, jobs): (Vec<_>, Vec<_>) = input
        .lines()
        .filter_map(Job::parse)
        .partition(Job::summary_check);
    let mut out = String::new();
    let build_problem = jobs.iter().any(|job| job.workflow == "Build");
    for job in jobs.iter().chain(&checks) {
        let title = format!("<b>{} / {}</b>", escape(job.workflow), escape(job.name));
        let link = format!("<a href=\"{}\">job</a>", escape(job.url));
        if job.result == "cancelled" {
            out.push_str(&format!("\n- {title} — {} · {link}\n", job.description("")));
            continue;
        }
        let log = failure_log(job.id);
        // Keep gate failures visible with their own logs. A gate can also fail on its own.
        let open = if build_problem && job.summary_check() {
            ""
        } else {
            " open"
        };
        let label = if job.summary_check() {
            "Summary check · "
        } else {
            ""
        };
        let reason = job.description(&log);
        out.push_str(&format!(
            "\n<details{open}><summary>{label}{title} ({reason}) · {link}</summary>\n\n"
        ));
        // A log can contain Markdown. Keep even a line of backticks inside its block.
        let longest = log.split(|c| c != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat(3.max(longest + 1));
        out.push_str(&format!(
            "{fence}text\n{}\n{fence}\n</details>\n",
            log.trim_end()
        ));
    }
    out
}

fn main_report(input: &str, failure_log: impl FnMut(&str) -> String) -> String {
    let mut jobs = input
        .lines()
        .filter_map(Job::parse)
        .filter(|job| !job.summary_check());
    let runner_only = jobs.clone().any(|job| job.unassigned) && jobs.all(|job| job.unassigned);
    let note = if runner_only {
        "The affected jobs were cancelled before GitHub assigned a runner. Retry the failed jobs when runners are available."
    } else {
        "Check the job details below before attributing a pull request failure to main."
    };
    format!(
        "{note} This issue closes when main's Build passes.\n{}",
        render(input, failure_log)
    )
}

fn main() -> io::Result<()> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let mut args = env::args().skip(1);
    let reader = args.next().expect("failure reader");
    let repo = args.next().expect("repository");
    let read_log = |id: &str| match Command::new(&reader)
        .args([repo.as_str(), id, "25"])
        .output()
    {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).into_owned()
        }
        _ => "(log not available)".to_string(),
    };
    let report = if args.next().as_deref() == Some("--main") {
        main_report(&input, read_log)
    } else {
        render(&input, read_log)
    };
    print!("{report}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_distinguishes_a_missing_runner_from_a_failed_build_step() {
        let jobs = "Build\tmacOS build\tcompleted\tcancelled\turl\t1\t0\t0\t-\n\
            Build\tbuild (macos-15)\tcompleted\tfailure\turl\t2\t42\t1\tCheck\n\
            Build\tBuild passed\tcompleted\tfailure\turl\t3\t42\t1\tCheck";
        let report = main_report(jobs, |id| {
            assert_ne!(id, "1");
            "gate failed".into()
        });
        assert!(report.contains("before GitHub assigned a runner"));
        assert_eq!(report.matches("Summary check").count(), 2);
        assert!(report.contains("<details>") && !report.contains("<details open>"));
        for extra in [
            "Build\tLinux\tcompleted\tfailure\turl\t4\t42\t3\tRun tests",
            "Build\tWindows\tcompleted\tcancelled\turl\t5\t-\t-\t-",
            "Build\tLinux\tcompleted\tcancelled\turl\t6\t42\t1\t-",
        ] {
            let mixed = main_report(&format!("{jobs}\n{extra}"), |_| "log".into());
            assert!(!mixed.contains("before GitHub assigned a runner"));
        }
        let gate = main_report(
            "Build\tBuild passed\tcompleted\tfailure\turl\t3\t42\t1\t-",
            |_| "gate failed".into(),
        );
        assert!(gate.contains("<details open>") && gate.contains("gate failed"));
        assert!(!gate.contains("before GitHub assigned a runner"));
    }

    #[test]
    fn runner_assignment_and_step_history_must_both_be_explicit() {
        let mut called = false;
        for (runner, steps, expected) in [
            ("0", "0", true),
            ("1", "0", false),
            ("0", "1", false),
            ("-", "0", false),
        ] {
            let row = format!("Build\tmacOS build\tcompleted\tcancelled\thttps://example.com/1\t1\t{runner}\t{steps}\t-");
            let html = render(&row, |_| {
                called = true;
                String::new()
            });
            assert_eq!(html.contains("before runner assignment"), expected);
            assert!(html.contains("cancelled") && html.contains("https://example.com/1"));
        }
        assert!(!called);
    }

    #[test]
    fn a_timeout_requires_both_the_install_step_and_timeout_evidence() {
        let step = "Run scripts/ci-apt-install.sh libgtk-3-dev";
        let failure = "Process completed with exit code 124.";
        for (name, result, log, expected) in [
            (step, "failure", failure, "Ubuntu package setup timed out"),
            (step, "timed_out", "", "Ubuntu package setup timed out"),
            (
                step,
                "failure",
                "repository unavailable",
                "Ubuntu package setup failed",
            ),
            ("Run cargo test", "failure", failure, "(failure)"),
            (
                "Run cargo test",
                "failure",
                "failed test: test_a",
                "Rust test failed",
            ),
            (
                "Run scripts/ci-apt-install.sh.other",
                "failure",
                failure,
                "(failure)",
            ),
        ] {
            let row = format!("Build\tLinux\tcompleted\t{result}\turl\t2\t42\t3\t{name}");
            let html = render(&row, |id| {
                assert_eq!(id, "2");
                log.into()
            });
            assert!(html.contains(expected) && html.contains(log), "{html}");
        }
    }

    #[test]
    fn independent_gate_failures_stay_open_and_logs_cannot_close_the_fence() {
        let input = "Build\tBuild passed\tcompleted\tfailure\turl\t3\t7\t1\t-\n\
            Standards\t<lint>\tcompleted\tfailure\turl\t4\t2\t1\t-\n\
            Build\ttest\tcompleted\tsuccess\turl\t5\t7\t1\t-\n\
            Build\tqueued\tqueued\t\turl\t6\t-\t0\t-";
        let html = render(input, |_| "line\n````\n</details>".into());
        assert_eq!(html.matches("<details open>").count(), 2);
        assert!(html.contains("&lt;lint&gt;"));
        assert!(html.contains("`````text\nline\n````\n</details>\n`````"));
        assert!(!html.contains("queued") && !html.contains("Build / test"));
    }
}
