use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand};

use crate::condition::{self, Condition};
use crate::reference::{self, Name};
use crate::rule::{self, Rule};

#[derive(Debug, Parser)]
#[command(
    name = "babysit",
    version,
    about,
    long_about = None,
    args_conflicts_with_subcommands = true,
    disable_help_subcommand = true,
    subcommand_negates_reqs = true,
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    #[command(flatten)]
    pub run: Option<Args>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Delete a snapshot file, keeping its `.lock`, so the next run records a fresh baseline
    Forget {
        /// The snapshot file to delete
        #[arg(long, value_name = "PATH")]
        snapshot: PathBuf,
    },
}

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Wake only on events matching at least one such rule, such as `'thread.* actor=@human'`;
    /// repeatable. With none, every event wakes, unless there is an `--until`
    #[arg(long, value_name = "RULE", value_parser = rule::parse)]
    pub on: Vec<Rule>,

    /// Never wake on an event matching this rule, even one an `--on` rule matches; repeatable
    #[arg(long, value_name = "RULE", value_parser = rule::parse)]
    pub ignore: Vec<Rule>,

    /// End the run once every target's current state meets at least one such condition, such as
    /// `'colour=green,red,amber'`, the first poll included; repeatable. With no `--on`, no event
    /// wakes the run
    #[arg(long, value_name = "CONDITION", value_parser = condition::parse)]
    pub until: Vec<Condition>,

    /// The pull requests, merge requests, issues, GitLab jobs and pipelines, and Slack threads to
    /// watch, each as its web URL or permalink, or inside a checkout as `#<number>` or GitLab's
    /// `!<number>`
    #[arg(value_name = "TARGET", required = true, value_parser = reference::parse_name)]
    pub targets: Vec<Name>,

    /// The file that keeps what babysit has seen between runs
    #[arg(long, value_name = "PATH")]
    pub snapshot: PathBuf,

    /// Write the envelope to this file, replaced whole, instead of to stdout
    #[arg(long, value_name = "FILE")]
    pub out: Option<PathBuf>,

    /// Time between polls of each target, such as `30s`, `10m`, or `1h`; longer than zero
    #[arg(long, value_name = "DURATION", default_value = "30s", value_parser = parse_interval)]
    pub interval: Duration,

    /// Wall-clock cap on the run; `0` polls each target once
    #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
    pub timeout: Option<Duration>,

    /// Print each body without HTML comments, with its whitespace collapsed, and cut to 200
    /// characters
    #[arg(long)]
    pub brief: bool,
}

fn parse_duration(given: &str) -> Result<Duration, String> {
    if given == "0" {
        return Ok(Duration::ZERO);
    }
    let invalid = || format!("`{given}` is not a whole number of `s`, `m`, or `h`");
    let unit = match given.chars().last() {
        Some('s') => 1,
        Some('m') => 60,
        Some('h') => 3_600,
        _ => return Err(invalid()),
    };
    let number = &given[..given.len() - 1];
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    let seconds = number
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(unit));
    seconds.map(Duration::from_secs).ok_or_else(invalid)
}

fn parse_interval(given: &str) -> Result<Duration, String> {
    let interval = parse_duration(given)?;
    if interval.is_zero() {
        return Err("the interval must be longer than zero".to_owned());
    }
    Ok(interval)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use clap::CommandFactory;

    use super::*;
    use crate::docs::checked_in_usage;

    #[test]
    fn parses_whole_durations_in_seconds_minutes_and_hours() {
        assert_eq!(parse_duration("0"), Ok(Duration::ZERO));
        assert_eq!(parse_duration("45s"), Ok(Duration::from_secs(45)));
        assert_eq!(parse_duration("10m"), Ok(Duration::from_secs(600)));
        assert_eq!(parse_duration("2h"), Ok(Duration::from_secs(7_200)));
    }

    #[test]
    fn rejects_malformed_durations() {
        for given in [
            "",
            "30",
            "s",
            "1.5m",
            "-1s",
            "+1s",
            "10ms",
            "1d",
            "99999999999999999999h",
        ] {
            assert!(parse_duration(given).is_err(), "{given}");
        }
        assert!(parse_interval("0s").is_err());
    }

    #[test]
    fn the_usage_reference_shows_the_help_babysit_prints() {
        let help = Cli::command().render_help();

        assert_eq!(checked_in_usage("help"), format!("```text\n{help}```"));
    }

    #[test]
    fn forget_takes_only_a_snapshot_path() {
        let cli = Cli::try_parse_from(["babysit", "forget", "--snapshot", "s.json"]).unwrap();

        assert!(cli.run.is_none());
        assert!(
            matches!(cli.command, Some(Command::Forget { snapshot }) if snapshot == Path::new("s.json"))
        );
    }

    #[test]
    fn rejects_malformed_arguments_before_running() {
        for args in [
            &["babysit"][..],
            &["babysit", "https://github.com/o/r/pull/1"],
            &["babysit", "--snapshot", "s.json"],
            &[
                "babysit",
                "--snapshot",
                "s.json",
                "https://github.com/o/r/discussions/1",
            ],
            &[
                "babysit",
                "--snapshot",
                "s.json",
                "--interval",
                "5",
                "https://github.com/o/r/pull/1",
            ],
            &[
                "babysit",
                "--snapshot",
                "s.json",
                "--on",
                "x",
                "https://github.com/o/r/pull/1",
            ],
            &[
                "babysit",
                "--snapshot",
                "s.json",
                "--until",
                "ci.settled",
                "https://github.com/o/r/pull/1",
            ],
            &[
                "babysit",
                "--snapshot",
                "s.json",
                "--until",
                "head=abc",
                "https://github.com/o/r/pull/1",
            ],
            &["babysit", "forget"],
            &["babysit", "forget", "--snapshot", "s.json", "#1"],
            &[
                "babysit",
                "forget",
                "--snapshot",
                "s.json",
                "--timeout",
                "0",
            ],
            &["babysit", "--snapshot", "s.json", "forget"],
            &["babysit", "help"],
        ] {
            assert!(Cli::try_parse_from(args).is_err(), "{args:?}");
        }
    }
}
