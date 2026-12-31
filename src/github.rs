use std::collections::BTreeMap;
use std::mem;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};

use crate::clock::{parse_rfc3339, rfc3339};
use crate::envelope::{ErrorKind, Forge};
use crate::exec::Exec;
use crate::forge::{
    Account, Assessment, Backend, Check, Ci, Comment, Failure, Hints, Merge, Poll, Position,
    Review, ReviewState, Target, TargetKind, TargetState, Thread, run_cli,
};
use crate::graphql::{Connection, Nodes, Paged, same_head};
use crate::reference::{Locus, Reference};
use crate::response::{self, Response};

const ACTION_REQUIRED: &str = "ACTION_REQUIRED";
const BOT_SUFFIX: &str = "[bot]";
const CLI: &str = "gh";
/// The `first` of the queries' comment connections.
const COMMENTS_PER_PAGE: usize = 100;
const EXIT_AUTH: i32 = 4;
/// The rollup and status-context state of a required check that has not reported.
const EXPECTED: &str = "EXPECTED";
const GITLAB_ONLY: &str = "only a GitLab URL names a job or pipeline";
const GRAPHQL_NOT_FOUND: &str = "NOT_FOUND";
const GRAPHQL_RATE_LIMITED: &str = "RATE_LIMITED";
const HEADER_POLL_INTERVAL: &str = "x-poll-interval";
const HEADER_REMAINING: &str = "x-ratelimit-remaining";
const HEADER_RESET: &str = "x-ratelimit-reset";
const HEADER_RETRY_AFTER: &str = "retry-after";
const ISSUE_POLL_QUERY: &str = concat!(
    include_str!("github/issue_poll.graphql"),
    include_str!("github/fragments.graphql"),
);
const NODE_FIELD: &str = "node";
const POLL_QUERY: &str = concat!(
    include_str!("github/poll.graphql"),
    include_str!("github/fragments.graphql"),
    include_str!("github/thread_fragments.graphql"),
);
/// How far before the newest known comment to look for changes the poll that saw it missed.
const RECENT_OVERLAP: Duration = Duration::from_hours(24);
const SECONDARY_RATE_LIMIT: &str = "secondary rate limit";
const STATUS_FORBIDDEN: u16 = 403;
const STATUS_GONE: u16 = 410;
const STATUS_NOT_FOUND: u16 = 404;
const STATUS_TOO_MANY_REQUESTS: u16 = 429;
const STATUS_UNAUTHORIZED: u16 = 401;
const THREAD_COMMENTS_QUERY: &str = concat!(
    include_str!("github/thread_comments.graphql"),
    include_str!("github/fragments.graphql"),
    include_str!("github/thread_fragments.graphql"),
);
const VIEWER_QUERY: &str = include_str!("github/viewer.graphql");

pub struct GitHub<'a, E> {
    exec: &'a E,
}

impl<'a, E: Exec> GitHub<'a, E> {
    pub fn new(exec: &'a E) -> Self {
        Self { exec }
    }

    /// The reply and its pacing, or the failure, classified from stdout before stderr.
    fn call(
        &self,
        args: &[&str],
        deadline: Option<SystemTime>,
    ) -> Result<(Response, Hints), Failure> {
        let output = run_cli(self.exec, Forge::GitHub, CLI, args, deadline)?;
        let reason = output.stderr.trim();
        if output.code == Some(EXIT_AUTH) {
            return Err(fatal(ErrorKind::Auth, reason));
        }
        let Some(response) = response::parse(&output.stdout) else {
            return Err(transient(&format!("gh printed no HTTP reply: {reason}")));
        };
        let hints = pacing(&response);
        if response.is_success() {
            return Ok((response, hints));
        }
        if rate_limited(&response) {
            return Err(rate_limit(hints));
        }
        match response.status {
            STATUS_UNAUTHORIZED | STATUS_FORBIDDEN => Err(fatal(ErrorKind::Auth, reason)),
            // A deleted issue, or any issue where issues are disabled, is gone.
            STATUS_GONE | STATUS_NOT_FOUND => {
                let message = format!("not found or not visible to gh: {reason}");
                Err(fatal(ErrorKind::TargetNotFound, &message))
            }
            status => Err(Failure::Transient {
                forge: Forge::GitHub,
                hints,
                message: format!("HTTP {status}: {reason}"),
            }),
        }
    }
}

impl<E: Exec> Backend for GitHub<'_, E> {
    fn resolve(
        &self,
        reference: &Reference,
        deadline: Option<SystemTime>,
    ) -> Result<(Target, Hints), Failure> {
        let Locus::Numbered {
            kind,
            number,
            project,
        } = &reference.locus
        else {
            unreachable!("only a Slack reference names a thread");
        };
        // The issues endpoint answers for a pull request too, with its own URL and node id.
        let resource = match kind {
            TargetKind::ChangeRequest => "pulls",
            TargetKind::Issue => "issues",
            TargetKind::Job | TargetKind::Pipeline => unreachable!("{GITLAB_ONLY}"),
        };
        let path = format!("repos/{project}/{resource}/{number}");
        let (response, hints) = self.call(
            &["api", "-i", "--hostname", &reference.host, &path],
            deadline,
        )?;
        if rest_names_secondary_limit(&response.body) {
            return Err(rate_limit(hints));
        }
        let found: RestTarget = decode(&response.body).map_err(|failure| failure.paced(hints))?;
        let target = Target {
            forge: Forge::GitHub,
            forge_id: found.node_id,
            host: reference.host.clone(),
            kind: match found.pull_request {
                Some(_) => TargetKind::ChangeRequest,
                None => *kind,
            },
            url: found.html_url,
        };
        Ok((target, hints))
    }

    fn poll(
        &self,
        target: &Target,
        known: Option<&Poll>,
        deadline: Option<SystemTime>,
    ) -> Result<(Poll, Hints), Failure> {
        let mut hints = Hints::default();
        let polled = match target.kind {
            TargetKind::ChangeRequest => self.poll_pages(target, known, deadline, &mut hints),
            TargetKind::Issue => self.poll_issue(target, known, deadline, &mut hints),
            TargetKind::Job | TargetKind::Pipeline => unreachable!("{GITLAB_ONLY}"),
        };
        match polled {
            Ok(poll) => Ok((poll, hints)),
            Err(failure) => Err(failure.paced(hints)),
        }
    }

    fn viewer(&self, host: &str, deadline: Option<SystemTime>) -> Result<(String, Hints), Failure> {
        let mut hints = Hints::default();
        let reply: Reply<ViewerData> = self
            .graphql(host, VIEWER_QUERY, &[], deadline, &mut hints)
            .map_err(|failure| failure.paced(hints))?;
        let viewer = reply
            .data
            .ok_or_else(|| transient("gh returned no viewer").paced(hints))?;
        Ok((viewer.viewer.id, hints))
    }
}

impl<E: Exec> GitHub<'_, E> {
    /// Pages every connection until it is complete, failing the poll if the head moves between pages.
    fn poll_pages(
        &self,
        target: &Target,
        known: Option<&Poll>,
        deadline: Option<SystemTime>,
        hints: &mut Hints,
    ) -> Result<Poll, Failure> {
        let mut checks = Paged::new(Forge::GitHub, "checks");
        let mut comments = Comments::new(known);
        let mut dismissals = Paged::new(Forge::GitHub, "dismissals");
        let mut reviews = Paged::new(Forge::GitHub, "reviews");
        let mut rules = Paged::new(Forge::GitHub, "rules");
        let mut suites = Paged::new(Forge::GitHub, "suites");
        let mut threads = Paged::new(Forge::GitHub, "threads");
        let mut classic = None;
        let mut first: Option<(String, Standing)> = None;
        let mut rollup_state = None;
        while !(checks.done()
            && comments.done()
            && dismissals.done()
            && reviews.done()
            && rules.done()
            && suites.done()
            && threads.done())
        {
            let mut variables = vec![("-f", format!("id={}", target.forge_id))];
            variables.extend(checks.variable());
            variables.extend(comments.variables());
            variables.extend(dismissals.variable());
            variables.extend(reviews.variable());
            variables.extend(rules.variable());
            variables.extend(suites.variable());
            variables.extend(threads.variable());
            let page: PullRequestPage = self
                .query(target, POLL_QUERY, &variables, deadline, hints)?
                .ok_or_else(|| gone(target))?;
            // CI is judged on the head only, so a latest listed commit that isn't it has none.
            let (rollup, head_suites) = page
                .commits
                .nodes
                .into_iter()
                .map(|node| node.commit)
                .find(|commit| commit.oid == page.head_ref_oid)
                .map_or((None, None), |commit| {
                    (commit.status_check_rollup, commit.check_suites)
                });
            match &first {
                None => {
                    // A head with no CI has no rollup, so there are no checks to page.
                    if rollup.is_none() {
                        checks.finish();
                    }
                    if head_suites.is_none() {
                        suites.finish();
                    }
                    if page.base_ref.is_none() {
                        rules.finish();
                    }
                    rollup_state = rollup.as_ref().map(|rollup| rollup.state.clone());
                    classic = page.base_ref.as_ref().map(BaseRef::classic);
                    first = Some((page.head_ref_oid, page.standing));
                }
                Some((head, _)) => same_head(Forge::GitHub, head, &page.head_ref_oid)?,
            }
            checks.take(rollup.and_then(|rollup| rollup.contexts))?;
            comments.take(page.comments, page.recent)?;
            dismissals.take(page.dismissals)?;
            reviews.take(page.reviews)?;
            rules.take(page.base_ref.and_then(|base| base.rules))?;
            suites.take(head_suites)?;
            threads.take(page.review_threads)?;
        }
        let (head, standing) = first.expect("every poll fetches a first page");
        let mut polled_threads = Vec::new();
        for node in threads.nodes {
            let comments = self.thread_comments(
                target,
                &head,
                &node.thread.id,
                node.comments,
                deadline,
                hints,
            )?;
            polled_threads.extend(thread(node.thread, comments));
        }
        let merge = standing.merge();
        let state = standing.lifecycle.state.into();
        let (state_changed_at, state_changed_by) = standing.change();
        Ok(Poll {
            ci: ci(
                rollup_state.as_deref(),
                &checks.nodes,
                &suites.nodes,
                required_checks(classic, rules.nodes).as_deref(),
            ),
            comments: comments.into_comments(),
            head: Some(head),
            merge,
            reviews: reviews
                .nodes
                .into_iter()
                .filter_map(|node| review(node, &dismissals.nodes))
                .collect(),
            state,
            state_changed_at,
            state_changed_by,
            threads: polled_threads,
            url: target.url.clone(),
        })
    }

    /// Pages the issue's comments until they are complete.
    fn poll_issue(
        &self,
        target: &Target,
        known: Option<&Poll>,
        deadline: Option<SystemTime>,
        hints: &mut Hints,
    ) -> Result<Poll, Failure> {
        let mut comments = Comments::new(known);
        loop {
            let mut variables = vec![("-f", format!("id={}", target.forge_id))];
            variables.extend(comments.variables());
            let page: IssuePage = self
                .query(target, ISSUE_POLL_QUERY, &variables, deadline, hints)?
                .ok_or_else(|| gone(target))?;
            comments.take(page.comments, page.recent)?;
            if !comments.done() {
                continue;
            }
            let state = page.lifecycle.state.into();
            let (state_changed_at, state_changed_by) = page.lifecycle.change();
            return Ok(Poll {
                ci: None,
                comments: comments.into_comments(),
                head: None,
                merge: None,
                reviews: Vec::new(),
                state,
                state_changed_at,
                state_changed_by,
                threads: Vec::new(),
                url: target.url.clone(),
            });
        }
    }

    /// A thread's comments, paging past the first page the poll query brought, still on `head`.
    fn thread_comments(
        &self,
        target: &Target,
        head: &str,
        thread_id: &str,
        first: Connection<CommentNode>,
        deadline: Option<SystemTime>,
        hints: &mut Hints,
    ) -> Result<Vec<CommentNode>, Failure> {
        let mut comments = Paged::new(Forge::GitHub, "comments");
        comments.take(Some(first))?;
        while !comments.done() {
            let mut variables = vec![("-f", format!("id={thread_id}"))];
            variables.extend(comments.variable());
            let page: ThreadPage = self
                .query(target, THREAD_COMMENTS_QUERY, &variables, deadline, hints)?
                .ok_or_else(|| transient(&format!("review thread {thread_id} vanished")))?;
            same_head(Forge::GitHub, head, &page.pull_request.head_ref_oid)?;
            comments.take(Some(page.comments))?;
        }
        Ok(comments.nodes)
    }

    /// The queried `node`, or `None` where GitHub reports it `NOT_FOUND`.
    fn query<T: DeserializeOwned>(
        &self,
        target: &Target,
        query: &str,
        variables: &[(&str, String)],
        deadline: Option<SystemTime>,
        hints: &mut Hints,
    ) -> Result<Option<T>, Failure> {
        let reply: Reply<Data<T>> =
            self.graphql(&target.host, query, variables, deadline, hints)?;
        let node = reply.data.and_then(|data| data.node);
        if node.is_none() && reply.errors.is_empty() {
            return Err(transient(&format!(
                "{} returned a null node with no error",
                target.url,
            )));
        }
        Ok(node)
    }

    /// The decoded reply, folding its pacing into `hints`; any GraphQL error but a missing `node`
    /// fails the call.
    fn graphql<T: DeserializeOwned>(
        &self,
        host: &str,
        query: &str,
        variables: &[(&str, String)],
        deadline: Option<SystemTime>,
        hints: &mut Hints,
    ) -> Result<Reply<T>, Failure> {
        let query = format!("query={query}");
        let mut args = vec!["api", "-i", "--hostname", host, "graphql", "-f", &query];
        for (flag, variable) in variables {
            args.extend([*flag, variable.as_str()]);
        }
        let (response, pacing) = self.call(&args, deadline)?;
        *hints = hints.merge(pacing);
        let reply: Reply<T> = decode(&response.body)?;
        let secondary = reply.message.as_deref().is_some_and(names_secondary_limit);
        if secondary || reply.errors.iter().any(GraphQlError::is_rate_limit) {
            return Err(rate_limit(pacing));
        }
        if let Some(error) = reply.errors.iter().find(|error| !error.is_missing_node()) {
            return Err(transient(&error.message));
        }
        Ok(reply)
    }
}

/// The comments outside threads. Where a full walk takes more than a page, the recently updated
/// ones are merged into the known ones instead, and walked in full only if the count disagrees.
enum Comments<'a> {
    Merged(Vec<Comment>),
    Recent {
        known: &'a [Comment],
        pages: Paged<RecentNode>,
        since: String,
        /// The count on the pages so far.
        total: Option<usize>,
    },
    Walked(Paged<CommentNode>),
}

impl<'a> Comments<'a> {
    fn new(known: Option<&'a Poll>) -> Self {
        let known = known.map_or(&[][..], |known| &known.comments);
        if known.len() <= COMMENTS_PER_PAGE {
            return Self::walk();
        }
        recent_since(known).map_or_else(Self::walk, |since| Self::Recent {
            known,
            pages: Paged::new(Forge::GitHub, "recent"),
            since,
            total: None,
        })
    }

    fn walk() -> Self {
        Self::Walked(Paged::new(Forge::GitHub, "comments"))
    }

    fn done(&self) -> bool {
        match self {
            Self::Merged(_) => true,
            Self::Recent { .. } => false,
            Self::Walked(pages) => pages.done(),
        }
    }

    fn variables(&self) -> Vec<(&'static str, String)> {
        let skip_walk = ("-F", "comments=false".to_owned());
        match self {
            Self::Merged(_) => vec![skip_walk],
            Self::Recent { pages, .. } => [skip_walk, ("-F", "recent=true".to_owned())]
                .into_iter()
                .chain(pages.variable())
                .collect(),
            Self::Walked(pages) => pages.variable().into_iter().collect(),
        }
    }

    fn take(
        &mut self,
        walked: Option<Connection<CommentNode>>,
        recent: Option<RecentPage>,
    ) -> Result<(), Failure> {
        let (known, pages, since, total) = match self {
            Self::Merged(_) => return Ok(()),
            Self::Recent {
                known,
                pages,
                since,
                total,
            } => (known, pages, since, total),
            Self::Walked(pages) => return pages.take(walked),
        };
        let (connection, count) = recent
            .map(|page| (page.connection, page.total_count))
            .unzip();
        pages.take(connection)?;
        // A comment posted between pages can hide an earlier deletion from the last page's count.
        if total.is_some() && *total != count {
            *self = Self::walk();
            return Ok(());
        }
        *total = count;
        let overlaps = pages
            .nodes
            .last()
            .is_some_and(|oldest| oldest.updated_at < *since);
        if !overlaps && !pages.done() {
            return Ok(());
        }
        let recent = mem::take(&mut pages.nodes);
        *self = merge(known, recent)
            .filter(|merged| Some(merged.len()) == count)
            .map_or_else(Self::walk, Self::Merged);
        Ok(())
    }

    fn into_comments(self) -> Vec<Comment> {
        match self {
            Self::Merged(comments) => comments,
            Self::Recent { .. } => unreachable!("a poll ends only once its comments are done"),
            Self::Walked(pages) => pages.nodes.into_iter().map(Comment::from).collect(),
        }
    }
}

/// The time a fetch must reach back to for every change `known` lacks.
fn recent_since(known: &[Comment]) -> Option<String> {
    let newest = known
        .iter()
        .map(|comment| comment.edited_at.as_ref().unwrap_or(&comment.at))
        .max()?;
    let since = parse_rfc3339(newest)?.checked_sub(RECENT_OVERLAP)?;
    Some(rfc3339(since))
}

/// `known` with each `recent` comment added or replaced, in the order GitHub walks them: by id,
/// since imported comments keep their original dates. `None` where an id isn't a number.
fn merge(known: &[Comment], recent: Vec<RecentNode>) -> Option<Vec<Comment>> {
    let recent = recent.into_iter().map(|node| Comment::from(node.comment));
    let merged: Option<BTreeMap<_, _>> = known
        .iter()
        .cloned()
        .chain(recent)
        .map(|comment| Some((comment.id.parse::<u64>().ok()?, comment)))
        .collect();
    merged.map(|merged| merged.into_values().collect())
}

fn pacing(response: &Response) -> Hints {
    Hints {
        poll_interval: response.seconds(HEADER_POLL_INTERVAL),
        reset: response
            .seconds(HEADER_RESET)
            .filter(|_| quota_spent(response))
            .map(|since_epoch| UNIX_EPOCH + since_epoch),
        retry_after: response.seconds(HEADER_RETRY_AFTER),
    }
}

/// A failed reply is a rate limit when it is a 429, spends the quota, or is a 403 naming a
/// secondary limit. A `retry-after` alone is not one.
fn rate_limited(response: &Response) -> bool {
    if response.status == STATUS_TOO_MANY_REQUESTS || quota_spent(response) {
        return true;
    }
    response.status == STATUS_FORBIDDEN && rest_names_secondary_limit(&response.body)
}

fn quota_spent(response: &Response) -> bool {
    response.header(HEADER_REMAINING) == Some("0")
}

fn rest_names_secondary_limit(body: &str) -> bool {
    serde_json::from_str::<RestError>(body).is_ok_and(|error| names_secondary_limit(&error.message))
}

fn names_secondary_limit(message: &str) -> bool {
    message.to_ascii_lowercase().contains(SECONDARY_RATE_LIMIT)
}

fn gone(target: &Target) -> Failure {
    let message = format!(
        "{} is gone: deleted, transferred, or no longer visible to gh's account",
        target.url,
    );
    fatal(ErrorKind::TargetNotFound, &message)
}

/// A pull request or issue as REST reports it; `pull_request` marks an issue that is one.
#[derive(Deserialize)]
struct RestTarget {
    html_url: String,
    node_id: String,
    pull_request: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct Reply<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<GraphQlError>,
    /// A REST-shaped error, as a secondary rate limit can arrive on a 200.
    message: Option<String>,
}

#[derive(Deserialize)]
struct GraphQlError {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    message: String,
    #[serde(default)]
    path: Vec<serde_json::Value>,
}

impl GraphQlError {
    fn is_missing_node(&self) -> bool {
        self.kind.as_deref() == Some(GRAPHQL_NOT_FOUND) && self.path == [NODE_FIELD]
    }

    fn is_rate_limit(&self) -> bool {
        self.kind.as_deref() == Some(GRAPHQL_RATE_LIMITED) || names_secondary_limit(&self.message)
    }
}

#[derive(Deserialize)]
struct RestError {
    message: String,
}

#[derive(Deserialize)]
struct Data<T> {
    node: Option<T>,
}

#[derive(Deserialize)]
struct ViewerData {
    viewer: Viewer,
}

#[derive(Deserialize)]
struct Viewer {
    id: String,
}

/// A connection skipped with `@include(if: false)` is absent.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestPage {
    /// `None` once the base branch is deleted.
    base_ref: Option<BaseRef>,
    commits: Nodes<CommitNode>,
    comments: Option<Connection<CommentNode>>,
    dismissals: Option<Connection<DismissalNode>>,
    head_ref_oid: String,
    recent: Option<RecentPage>,
    review_threads: Option<Connection<ThreadNode>>,
    reviews: Option<Connection<ReviewNode>>,
    #[serde(flatten)]
    standing: Standing,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Standing {
    #[serde(flatten)]
    lifecycle: Lifecycle,
    merge_state_status: String,
    mergeable: String,
    merged_at: Option<String>,
    merged_by: Option<Author>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Lifecycle {
    state: State,
    /// The latest close or reopen, which is a merged pull request's close too.
    state_changes: Nodes<StateChangeNode>,
}

#[derive(Deserialize)]
struct IssuePage {
    comments: Option<Connection<CommentNode>>,
    #[serde(flatten)]
    lifecycle: Lifecycle,
    recent: Option<RecentPage>,
}

/// A page of comments, the latest updated first.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecentPage {
    #[serde(flatten)]
    connection: Connection<RecentNode>,
    total_count: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecentNode {
    #[serde(flatten)]
    comment: CommentNode,
    updated_at: String,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum StateChangeNode {
    ClosedEvent(StateChange),
    ReopenedEvent(StateChange),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StateChange {
    actor: Option<Author>,
    created_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadPage {
    comments: Connection<CommentNode>,
    pull_request: PullRequestHead,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestHead {
    head_ref_oid: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BaseRef {
    /// Classic branch protection in full, `None` unless the viewer administers the repository.
    branch_protection_rule: Option<BranchProtectionRule>,
    /// Classic branch protection as it binds the viewer, so empty for an admin it doesn't bind.
    ref_update_rule: Option<RefUpdateRule>,
    rules: Option<Connection<RulesetRule>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BranchProtectionRule {
    #[serde(default)]
    required_status_checks: Vec<ProtectionCheck>,
}

#[derive(Deserialize)]
struct ProtectionCheck {
    app: Option<DatabaseId>,
    context: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefUpdateRule {
    #[serde(default)]
    required_status_check_contexts: Vec<String>,
}

impl BaseRef {
    fn classic(&self) -> Vec<Requirement> {
        let full = self.branch_protection_rule.iter().flat_map(|rule| {
            rule.required_status_checks.iter().map(|check| Requirement {
                app: check.app.as_ref().map(|app| app.database_id).into(),
                context: check.context.clone(),
            })
        });
        let binding = self.ref_update_rule.iter().flat_map(|rule| {
            rule.required_status_check_contexts
                .iter()
                .map(|context| Requirement {
                    app: RequiredApp::Unknown,
                    context: context.clone(),
                })
        });
        full.chain(binding).collect()
    }
}

/// One rule of a ruleset, which lists checks only when it requires them.
#[derive(Deserialize)]
struct RulesetRule {
    parameters: Option<RulesetParameters>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RulesetParameters {
    #[serde(default)]
    required_status_checks: Vec<RulesetCheck>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RulesetCheck {
    context: String,
    integration_id: Option<u64>,
}

impl From<RulesetCheck> for Requirement {
    fn from(check: RulesetCheck) -> Self {
        Self {
            app: check.integration_id.into(),
            context: check.context,
        }
    }
}

struct Requirement {
    app: RequiredApp,
    context: String,
}

enum RequiredApp {
    Any,
    Only(u64),
    /// The requirement may name an app the source doesn't show, as `refUpdateRule` never does.
    Unknown,
}

/// An app id where the requirement names one, any app where it names none.
impl From<Option<u64>> for RequiredApp {
    fn from(app: Option<u64>) -> Self {
        app.map_or(Self::Any, Self::Only)
    }
}

#[derive(Deserialize)]
struct CommitNode {
    commit: Commit,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Commit {
    check_suites: Option<Connection<SuiteNode>>,
    oid: String,
    status_check_rollup: Option<Rollup>,
}

#[derive(Deserialize)]
struct Rollup {
    contexts: Option<Connection<ContextNode>>,
    state: String,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum ContextNode {
    CheckRun(CheckRunNode),
    StatusContext(StatusContextNode),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckRunNode {
    check_suite: Option<CheckSuite>,
    conclusion: Option<String>,
    database_id: u64,
    details_url: Option<String>,
    is_required: bool,
    name: String,
    status: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckSuite {
    app: Option<DatabaseId>,
    /// Present only for GitHub Actions, whose check run ids are job ids.
    workflow_run: Option<WorkflowRun>,
}

#[derive(Deserialize)]
struct WorkflowRun {
    event: String,
    workflow: DatabaseId,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DatabaseId {
    database_id: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SuiteNode {
    check_runs: TotalCount,
    conclusion: Option<String>,
    workflow_run: Option<SuiteRun>,
}

#[derive(Deserialize)]
struct SuiteRun {
    url: String,
    workflow: WorkflowName,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TotalCount {
    total_count: u64,
}

#[derive(Deserialize)]
struct WorkflowName {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusContextNode {
    context: String,
    is_required: bool,
    state: String,
    target_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommentNode {
    author: Option<Author>,
    body: String,
    created_at: String,
    full_database_id: String,
    editor: Option<Author>,
    last_edited_at: Option<String>,
    #[serde(default)]
    pull_request_review: Option<ReviewRef>,
    url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DismissalNode {
    actor: Option<Author>,
    created_at: String,
    review: Option<ReviewRef>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewRef {
    full_database_id: String,
    state: ReviewNodeState,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewNode {
    author: Option<Author>,
    body: String,
    full_database_id: String,
    state: ReviewNodeState,
    submitted_at: Option<String>,
    url: String,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ReviewNodeState {
    Approved,
    ChangesRequested,
    Commented,
    Dismissed,
    Pending,
}

#[derive(Deserialize)]
struct ThreadNode {
    comments: Connection<CommentNode>,
    #[serde(flatten)]
    thread: ThreadFields,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadFields {
    id: String,
    is_resolved: bool,
    line: Option<u64>,
    path: String,
    resolved_by: Option<Author>,
}

#[derive(Clone, Deserialize)]
struct Author {
    #[serde(rename = "__typename")]
    typename: Typename,
    id: Option<String>,
    login: String,
}

#[derive(Clone, Deserialize)]
enum Typename {
    Bot,
    User,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum State {
    Closed,
    Merged,
    Open,
}

/// GraphQL reports a bot's login bare where REST suffixes it `[bot]`, except through `User`-typed
/// fields such as `resolvedBy`, which name an app by its suffixed login.
impl From<Author> for Account {
    fn from(author: Author) -> Self {
        match author.typename {
            Typename::Bot => Self {
                bot: Some(true),
                id: author.id,
                login: format!("{}{BOT_SUFFIX}", author.login),
            },
            Typename::User => Self {
                bot: Some(author.login.ends_with(BOT_SUFFIX)),
                id: author.id,
                login: author.login,
            },
            Typename::Other => Self {
                bot: None,
                id: author.id,
                login: author.login,
            },
        }
    }
}

impl From<CommentNode> for Comment {
    fn from(node: CommentNode) -> Self {
        Self {
            actor: node.author.map(Account::from),
            at: node.created_at,
            body: node.body,
            edited_at: node.last_edited_at,
            editor: node.editor.map(Account::from),
            id: node.full_database_id,
            reply_to: None,
            review_id: node
                .pull_request_review
                .map(|review| review.full_database_id),
            url: node.url,
        }
    }
}

/// A pending review is the viewer's unsubmitted draft, so it is left out.
fn review(node: ReviewNode, dismissals: &[DismissalNode]) -> Option<Review> {
    let state = match node.state {
        ReviewNodeState::Approved => ReviewState::Approved,
        ReviewNodeState::ChangesRequested => ReviewState::ChangesRequested,
        ReviewNodeState::Commented => ReviewState::Commented,
        ReviewNodeState::Dismissed => ReviewState::Dismissed,
        ReviewNodeState::Pending => return None,
    };
    let dismissal = dismissals.iter().rfind(|dismissal| {
        dismissal
            .review
            .as_ref()
            .is_some_and(|review| review.full_database_id == node.full_database_id)
    });
    Some(Review {
        actor: node.author.map(Account::from),
        at: Some(node.submitted_at?),
        body: node.body,
        forge_id: Some(node.full_database_id.clone()),
        id: node.full_database_id,
        lapses: false,
        state,
        url: node.url,
        withdrawn_at: dismissal.map(|dismissal| dismissal.created_at.clone()),
        withdrawn_by: dismissal
            .and_then(|dismissal| dismissal.actor.clone())
            .map(Account::from),
    })
}

/// The thread with its submitted comments, or `None` when it holds only draft ones.
fn thread(node: ThreadFields, comments: Vec<CommentNode>) -> Option<Thread> {
    let comments: Vec<Comment> = comments
        .into_iter()
        .filter(|comment| {
            comment
                .pull_request_review
                .as_ref()
                .is_none_or(|review| review.state != ReviewNodeState::Pending)
        })
        .map(Comment::from)
        .collect();
    let first = comments.first()?;
    Some(Thread {
        id: node.id,
        position: Some(Position {
            line: node.line,
            path: node.path,
        }),
        reply_to: first.id.clone(),
        resolved: node.is_resolved,
        resolved_by: node.resolved_by.map(Account::from),
        url: first.url.clone(),
        comments,
    })
}

impl CheckRunNode {
    /// What attempts of one check share besides its name: its workflow and the event that
    /// triggered it, or its app outside Actions.
    fn source(&self) -> Option<(u64, Option<&str>)> {
        let suite = self.check_suite.as_ref()?;
        if let Some(run) = &suite.workflow_run {
            return Some((run.workflow.database_id, Some(&run.event)));
        }
        suite.app.as_ref().map(|app| (app.database_id, None))
    }
}

impl ContextNode {
    fn is_required(&self) -> bool {
        match self {
            Self::CheckRun(run) => run.is_required,
            Self::StatusContext(status) => status.is_required,
        }
    }

    /// Where the apps can't be compared, GitHub's own `isRequired` flag says whether it was.
    fn meets(&self, requirement: &Requirement) -> bool {
        let name = match self {
            Self::CheckRun(run) => &run.name,
            Self::StatusContext(status) => &status.context,
        };
        if *name != requirement.context {
            return false;
        }
        match (&requirement.app, self) {
            (RequiredApp::Any, _) => true,
            (RequiredApp::Only(required), Self::CheckRun(run)) => {
                let app = run
                    .check_suite
                    .as_ref()
                    .and_then(|suite| suite.app.as_ref());
                app.is_some_and(|app| app.database_id == *required)
            }
            // A status names no app.
            (RequiredApp::Only(_), Self::StatusContext(_)) | (RequiredApp::Unknown, _) => {
                self.is_required()
            }
        }
    }
}

/// The base branch's required checks from classic protection and rulesets, or `None` where
/// classic protection couldn't be read.
fn required_checks(
    classic: Option<Vec<Requirement>>,
    rules: Vec<RulesetRule>,
) -> Option<Vec<Requirement>> {
    let rulesets = rules
        .into_iter()
        .filter_map(|rule| rule.parameters)
        .flat_map(|parameters| parameters.required_status_checks)
        .map(Requirement::from);
    classic.map(|classic| classic.into_iter().chain(rulesets).collect())
}

impl SuiteNode {
    /// The workflow run awaiting a maintainer's approval, where this suite is a held workflow.
    fn held(&self) -> Option<&SuiteRun> {
        if self.conclusion.as_deref() != Some(ACTION_REQUIRED) || self.check_runs.total_count > 0 {
            return None;
        }
        self.workflow_run.as_ref()
    }
}

/// The head's checks at their latest attempts, deciding on the required ones when any exist, or
/// `None` where the head has neither a rollup nor a held workflow.
/// `required` is `None` where the base branch's required set couldn't be read.
fn ci(
    rollup_state: Option<&str>,
    contexts: &[ContextNode],
    suites: &[SuiteNode],
    required: Option<&[Requirement]>,
) -> Option<Ci> {
    let any_required = required.is_some_and(|required| !required.is_empty())
        || contexts.iter().any(ContextNode::is_required);
    // A required check yet to report holds green back but not amber: GitHub doesn't list the
    // jobs held behind an approval.
    let all_reported = required.is_some_and(|required| {
        required
            .iter()
            .all(|requirement| contexts.iter().any(|context| context.meets(requirement)))
    });
    let superseded = |run: &CheckRunNode| {
        contexts.iter().any(|other| match other {
            ContextNode::CheckRun(other) => {
                other.name == run.name
                    && other.source() == run.source()
                    && other.database_id > run.database_id
            }
            ContextNode::StatusContext(_) => false,
        })
    };
    let expected_seen = contexts.iter().any(|context| match context {
        ContextNode::StatusContext(status) => status.state == EXPECTED,
        ContextNode::CheckRun(_) => false,
    });
    let mut checks: Vec<Check> = contexts
        .iter()
        .filter_map(|context| {
            let deciding = context.is_required() || !any_required;
            match context {
                ContextNode::CheckRun(run) if superseded(run) => None,
                ContextNode::CheckRun(run) => Some(Check {
                    assessment: check_run_assessment(&run.status, run.conclusion.as_deref()),
                    conclusion: run
                        .conclusion
                        .as_ref()
                        .unwrap_or(&run.status)
                        .to_ascii_lowercase(),
                    deciding,
                    job_id: run
                        .check_suite
                        .as_ref()
                        .and_then(|suite| suite.workflow_run.as_ref())
                        .map(|_| run.database_id.to_string()),
                    name: run.name.clone(),
                    url: run.details_url.clone(),
                }),
                ContextNode::StatusContext(status) => Some(Check {
                    assessment: status_assessment(&status.state),
                    conclusion: status.state.to_ascii_lowercase(),
                    deciding,
                    job_id: None,
                    name: status.context.clone(),
                    url: status.target_url.clone(),
                }),
            }
        })
        .collect();
    // An expecting rollup with no expected context awaits a required check the base's
    // protection doesn't show.
    let required_known = all_reported && (expected_seen || rollup_state != Some(EXPECTED));
    // A required check yet to report may sit behind the approval.
    let held_deciding = !any_required || !required_known;
    checks.extend(suites.iter().filter_map(SuiteNode::held).map(|run| Check {
        assessment: Assessment::Waiting,
        conclusion: ACTION_REQUIRED.to_ascii_lowercase(),
        deciding: held_deciding,
        job_id: None,
        name: run.workflow.name.clone(),
        url: Some(run.url.clone()),
    }));
    if rollup_state.is_none() && checks.is_empty() {
        return None;
    }
    Some(Ci {
        checks,
        required_known,
    })
}

/// A completed run without a conclusion, or a word this mapping doesn't know, is unsettled.
fn check_run_assessment(status: &str, conclusion: Option<&str>) -> Assessment {
    match (conclusion, status) {
        (Some("SUCCESS" | "NEUTRAL" | "SKIPPED"), _) => Assessment::Passed,
        (Some("CANCELLED" | "FAILURE" | "STARTUP_FAILURE" | "TIMED_OUT"), _) => Assessment::Failed,
        (Some(ACTION_REQUIRED | "STALE"), _) | (None, "WAITING") => Assessment::Waiting,
        _ => Assessment::Pending,
    }
}

fn status_assessment(state: &str) -> Assessment {
    match state {
        "SUCCESS" => Assessment::Passed,
        "ERROR" | "FAILURE" => Assessment::Failed,
        EXPECTED => Assessment::Waiting,
        _ => Assessment::Pending,
    }
}

impl Standing {
    fn merge(&self) -> Option<Merge> {
        match (self.mergeable.as_str(), self.merge_state_status.as_str()) {
            ("CONFLICTING", _) => Some(Merge::Conflicted),
            ("UNKNOWN", _) | (_, "UNKNOWN") => None,
            (_, "BEHIND") => Some(Merge::Behind),
            _ => Some(Merge::Clean),
        }
    }

    /// When and by whom the pull request entered its state.
    fn change(self) -> (Option<String>, Option<Account>) {
        if matches!(self.lifecycle.state, State::Merged) {
            return (self.merged_at, self.merged_by.map(Account::from));
        }
        self.lifecycle.change()
    }
}

impl Lifecycle {
    /// When and by whom the latest close or reopen happened, if it set the current state.
    fn change(self) -> (Option<String>, Option<Account>) {
        let latest = self.state_changes.nodes.into_iter().last();
        let (at, by) = match (self.state, latest) {
            (State::Closed, Some(StateChangeNode::ClosedEvent(change)))
            | (State::Open, Some(StateChangeNode::ReopenedEvent(change))) => {
                (Some(change.created_at), change.actor)
            }
            _ => (None, None),
        };
        (at, by.map(Account::from))
    }
}

impl From<State> for TargetState {
    fn from(state: State) -> Self {
        match state {
            State::Closed => Self::Closed,
            State::Merged => Self::Merged,
            State::Open => Self::Open,
        }
    }
}

fn decode<T: DeserializeOwned>(body: &str) -> Result<T, Failure> {
    serde_json::from_str(body)
        .map_err(|error| transient(&format!("unreadable reply from gh: {error}")))
}

fn rate_limit(hints: Hints) -> Failure {
    Failure::RateLimited {
        forge: Forge::GitHub,
        hints,
    }
}

fn transient(message: &str) -> Failure {
    Failure::transient(Forge::GitHub, message)
}

fn fatal(kind: ErrorKind, message: &str) -> Failure {
    Failure::fatal(Forge::GitHub, kind, message)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use super::*;
    use serde_json::{Value, json};

    use crate::diff;
    use crate::docs::{README, checked_in_usage, json_block};
    use crate::envelope::{self, Envelope, Outcome, Summary};
    use crate::exec::{self, Limit, Output, Script};
    use crate::forge::{self, Colour, Snapshot, fatal_kind};
    use crate::reference;
    use crate::rule;

    const NODE_ID: &str = "PR_kwDOVQ0d8c8AAAABJm7W-Q";
    const RESOLVE: &str = "gh api -i --hostname github.com repos/brzzdev/babysit/pulls/15";

    fn reference() -> Reference {
        reference::parse("https://github.com/brzzdev/babysit/pull/15").unwrap()
    }

    fn target() -> Target {
        Target {
            forge: Forge::GitHub,
            forge_id: NODE_ID.to_owned(),
            host: "github.com".to_owned(),
            kind: TargetKind::ChangeRequest,
            url: "https://github.com/brzzdev/babysit/pull/15".to_owned(),
        }
    }

    fn gh(code: i32, stdout: &str, stderr: &str) -> Output {
        Output {
            code: Some(code),
            stderr: stderr.to_owned(),
            stdout: stdout.to_owned(),
        }
    }

    fn resolve_with(result: Result<Output, exec::Error>) -> Result<Target, Failure> {
        let exec = Script::new([(RESOLVE.to_owned(), result)]);
        GitHub::new(&exec)
            .resolve(&reference(), None)
            .map(|(target, _)| target)
    }

    #[test]
    fn resolves_a_pull_request_to_its_url_and_node_id() {
        let resolved = resolve_with(Ok(gh(0, include_str!("github/fixtures/resolve.http"), "")));

        assert_eq!(resolved.unwrap(), target());
    }

    fn issue() -> Target {
        Target {
            forge_id: ISSUE_ID.to_owned(),
            kind: TargetKind::Issue,
            url: "https://github.com/brzzdev/babysit/issues/9".to_owned(),
            ..target()
        }
    }

    fn resolve_issue(output: Output) -> Result<Target, Failure> {
        let exec = Script::new([(
            "gh api -i --hostname github.com repos/brzzdev/babysit/issues/9".to_owned(),
            Ok(output),
        )]);
        let reference = reference::parse("https://github.com/brzzdev/babysit/issues/9").unwrap();
        GitHub::new(&exec)
            .resolve(&reference, None)
            .map(|(target, _)| target)
    }

    #[test]
    fn resolves_an_issue_to_its_url_and_node_id() {
        let resolved = resolve_issue(gh(
            0,
            include_str!("github/fixtures/resolve_issue.http"),
            "",
        ));

        assert_eq!(resolved.unwrap(), issue());
    }

    #[test]
    fn resolves_an_issue_that_is_a_pull_request_to_the_pull_request() {
        let stdout = include_str!("github/fixtures/resolve_issue_pull.http");

        let resolved = resolve_issue(gh(0, stdout, "")).unwrap();

        assert_eq!(
            resolved,
            Target {
                forge: Forge::GitHub,
                forge_id: "PR_kwDOVQ0d8c8AAAABJqUrxg".to_owned(),
                host: "github.com".to_owned(),
                kind: TargetKind::ChangeRequest,
                url: "https://github.com/brzzdev/babysit/pull/38".to_owned(),
            },
        );
    }

    #[test]
    fn an_issue_gone_or_disabled_is_not_found() {
        let failure = resolve_issue(gh(
            1,
            include_str!("github/fixtures/resolve_issue_gone.http"),
            "gh: Issues are disabled for this repo (HTTP 410)",
        ))
        .unwrap_err();

        assert_eq!(fatal_kind(&failure), ErrorKind::TargetNotFound);
    }

    #[test]
    fn a_secondary_rate_limit_on_a_200_resolve_is_a_rate_limit() {
        let stdout = include_str!("github/fixtures/resolve_secondary_rate_limit.http");

        let failure = resolve_with(Ok(gh(0, stdout, ""))).unwrap_err();

        assert!(matches!(
            failure,
            Failure::RateLimited { hints, .. } if hints.retry_after == Some(Duration::from_secs(120))
        ));
    }

    #[test]
    fn a_missing_pull_request_is_not_found() {
        let failure = resolve_with(Ok(gh(
            1,
            include_str!("github/fixtures/resolve_not_found.http"),
            "gh: Not Found (HTTP 404)",
        )))
        .unwrap_err();

        assert_eq!(fatal_kind(&failure), ErrorKind::TargetNotFound);
    }

    const HEAD: &str = "dfd1945e66eb0008cad921a1230fd2c533598845";
    const ISSUE_ID: &str = "I_kwDOVQ0d8c8AAAABYhoF-w";
    const JOB_ID: &str = "118827308709";
    /// When #30 merged, which its close event shares.
    const MERGED_AT: &str = "2026-10-20T19:08:24Z";
    const POLLED_ID: &str = "PR_kwDOVQ0d8c8AAAABJn0ayQ";
    const THREAD_ID: &str = "PRRT_kwDOVQ0d8c6ueY8r";

    fn polled() -> Target {
        Target {
            forge: Forge::GitHub,
            forge_id: POLLED_ID.to_owned(),
            host: "github.com".to_owned(),
            kind: TargetKind::ChangeRequest,
            url: "https://github.com/brzzdev/babysit/pull/30".to_owned(),
        }
    }

    fn graphql(
        query: &str,
        variables: &str,
        stdout: &str,
    ) -> (String, Result<Output, exec::Error>) {
        let call = format!("gh api -i --hostname github.com graphql -f query={query} {variables}");
        (call, Ok(gh(0, stdout, "")))
    }

    fn first_page(stdout: &str) -> (String, Result<Output, exec::Error>) {
        graphql(POLL_QUERY, &format!("-f id={POLLED_ID}"), stdout)
    }

    fn second_page(stdout: &str, code: i32) -> (String, Result<Output, exec::Error>) {
        let call = format!(
            "gh api -i --hostname github.com graphql -f query={POLL_QUERY} -f id={POLLED_ID} \
             -F checks=false -F comments=false -F dismissals=false -f reviewsAfter=REVIEWS_1 \
             -F rules=false -F suites=false -F threads=false"
        );
        (call, Ok(gh(code, stdout, "")))
    }

    /// Reviews over two pages, then the thread's second page of comments answered by `thread_page`.
    fn paged(thread_page: &str) -> [(String, Result<Output, exec::Error>); 3] {
        [
            first_page(include_str!("github/fixtures/poll_page_1.http")),
            graphql(
                POLL_QUERY,
                &format!(
                    "-f id={POLLED_ID} -F checks=false -F comments=false -F dismissals=false -f reviewsAfter=REVIEWS_1 \
                     -F rules=false -F suites=false -F threads=false"
                ),
                include_str!("github/fixtures/poll_page_2.http"),
            ),
            graphql(
                THREAD_COMMENTS_QUERY,
                &format!("-f id={THREAD_ID} -f commentsAfter=THREAD_1"),
                thread_page,
            ),
        ]
    }

    fn poll_hinted(
        calls: impl IntoIterator<Item = (String, Result<Output, exec::Error>)>,
    ) -> Result<(Poll, Hints), Failure> {
        let exec = Script::new(calls);
        GitHub::new(&exec).poll(&polled(), None, None)
    }

    fn poll_with(
        calls: impl IntoIterator<Item = (String, Result<Output, exec::Error>)>,
    ) -> Result<Poll, Failure> {
        poll_hinted(calls).map(|(poll, _)| poll)
    }

    /// The failure of a poll whose first call answers `stdout`, exiting 1 as gh does on an error.
    fn poll_failing(stdout: &str) -> Failure {
        let (call, _) = first_page("");
        poll_with([(call, Ok(gh(1, stdout, "gh: failed")))]).unwrap_err()
    }

    fn message(failure: &Failure) -> &str {
        match failure {
            Failure::Fatal { message, .. } | Failure::Transient { message, .. } => message,
            other => panic!("no message: {other:?}"),
        }
    }

    fn retry_after(seconds: u64) -> Hints {
        Hints {
            retry_after: Some(Duration::from_secs(seconds)),
            ..Hints::default()
        }
    }

    fn rate_limit_hints(failure: &Failure) -> Hints {
        match failure {
            Failure::RateLimited { hints, .. } => *hints,
            other => panic!("not a rate limit: {other:?}"),
        }
    }

    fn transient_hints(failure: &Failure) -> Hints {
        match failure {
            Failure::Transient { hints, .. } => *hints,
            other => panic!("not transient: {other:?}"),
        }
    }

    const BRZZDEV_ID: &str = "MDQ6VXNlcjE1Njg3NDUw";
    const GITAR_ID: &str = "BOT_kgDOgitar";

    fn account(login: &str, bot: bool, id: &str) -> Account {
        Account {
            bot: Some(bot),
            id: Some(id.to_owned()),
            login: login.to_owned(),
        }
    }

    fn brzzdev() -> Account {
        account("brzzdev", false, BRZZDEV_ID)
    }

    fn gitar() -> Account {
        account("gitar-bot[bot]", true, GITAR_ID)
    }

    fn expected() -> Poll {
        let thread_comment = |id: &str, review: &str, body: &str, at: &str, actor| Comment {
            actor,
            at: at.to_owned(),
            body: body.to_owned(),
            edited_at: None,
            editor: None,
            id: id.to_owned(),
            reply_to: None,
            review_id: Some(review.to_owned()),
            url: format!("https://github.com/brzzdev/babysit/pull/30#discussion_r{id}"),
        };
        let review = |id: &str, at: &str, actor| Review {
            actor,
            at: Some(at.to_owned()),
            body: String::new(),
            forge_id: Some(id.to_owned()),
            id: id.to_owned(),
            lapses: false,
            state: ReviewState::Commented,
            url: format!("https://github.com/brzzdev/babysit/pull/30#pullrequestreview-{id}"),
            withdrawn_at: None,
            withdrawn_by: None,
        };
        Poll {
            ci: Some(Ci {
                checks: vec![Check {
                    assessment: Assessment::Passed,
                    conclusion: "success".to_owned(),
                    deciding: true,
                    job_id: Some(JOB_ID.to_owned()),
                    name: "test".to_owned(),
                    url: Some(format!(
                        "https://github.com/brzzdev/babysit/actions/runs/39480449747/job/{JOB_ID}"
                    )),
                }],
                required_known: true,
            }),
            comments: vec![Comment {
                actor: Some(brzzdev()),
                at: "2026-10-20T19:07:43Z".to_owned(),
                body: "Paul's Codex:\n\n> Review verdict: Approved\n".to_owned(),
                edited_at: Some("2026-10-20T19:20:00Z".to_owned()),
                editor: Some(brzzdev()),
                id: "6298972911".to_owned(),
                reply_to: None,
                review_id: None,
                url: "https://github.com/brzzdev/babysit/pull/30#issuecomment-6298972911"
                    .to_owned(),
            }],
            head: Some(HEAD.to_owned()),
            merge: None,
            reviews: vec![
                review("5590010588", "2026-10-20T18:52:30Z", Some(brzzdev())),
                review("5590011214", "2026-10-20T18:52:33Z", Some(gitar())),
            ],
            state: TargetState::Merged,
            state_changed_at: Some(MERGED_AT.to_owned()),
            state_changed_by: Some(brzzdev()),
            threads: vec![Thread {
                comments: vec![
                    thread_comment(
                        "4328942196",
                        "5590010588",
                        "Reject durations that overflow SystemTime.",
                        "2026-10-20T18:52:30Z",
                        Some(brzzdev()),
                    ),
                    thread_comment(
                        "4329001432",
                        "5590011214",
                        "Fixed in 0b1ff04.",
                        "2026-10-20T18:58:01Z",
                        Some(gitar()),
                    ),
                ],
                id: THREAD_ID.to_owned(),
                position: Some(Position {
                    line: Some(84),
                    path: "src/run.rs".to_owned(),
                }),
                reply_to: "4328942196".to_owned(),
                resolved: true,
                resolved_by: Some(brzzdev()),
                url: "https://github.com/brzzdev/babysit/pull/30#discussion_r4328942196".to_owned(),
            }],
            url: polled().url,
        }
    }

    #[test]
    fn polls_an_issue_for_its_comments_and_state_alone() {
        let exec = Script::new([graphql(
            ISSUE_POLL_QUERY,
            &format!("-f id={ISSUE_ID}"),
            include_str!("github/fixtures/issue_poll.http"),
        )]);
        let comment = |id: &str, body: &str, at: &str| Comment {
            actor: Some(brzzdev()),
            at: at.to_owned(),
            body: body.to_owned(),
            edited_at: None,
            editor: None,
            id: id.to_owned(),
            reply_to: None,
            review_id: None,
            url: format!("https://github.com/brzzdev/babysit/issues/9#issuecomment-{id}"),
        };

        let (poll, _) = GitHub::new(&exec).poll(&issue(), None, None).unwrap();

        assert_eq!(
            poll,
            Poll {
                ci: None,
                comments: vec![
                    comment(
                        "6290682886",
                        "Inherited from [How does a caller say which events wake baby",
                        "2026-10-20T12:19:30Z",
                    ),
                    comment("6297001219", "Resolved.", "2026-10-20T17:29:00Z"),
                ],
                head: None,
                merge: None,
                reviews: Vec::new(),
                state: TargetState::Closed,
                state_changed_at: Some("2026-10-20T17:29:02Z".to_owned()),
                state_changed_by: Some(brzzdev()),
                threads: Vec::new(),
                url: issue().url,
            },
        );
    }

    /// Comments 1000 to 1100, posted an hour apart, the last at 19:00 on 20 October.
    fn past_a_page() -> Poll {
        let comments = (1000..=1100).map(|id| Comment {
            at: posted_at(id),
            ..forge::comment(&id.to_string())
        });
        Poll {
            comments: comments.collect(),
            ..forge::poll(&[])
        }
    }

    fn posted_at(id: u64) -> String {
        let first = parse_rfc3339("2026-10-16T15:00:00Z").unwrap();
        rfc3339(first + Duration::from_hours(id - 1000))
    }

    fn unedited(id: u64) -> Value {
        json!({
            "author": { "__typename": "User", "id": BRZZDEV_ID, "login": "brzzdev" },
            "body": format!("comment {id}"),
            "createdAt": posted_at(id),
            "editor": null,
            "fullDatabaseId": id.to_string(),
            "lastEditedAt": null,
            "updatedAt": posted_at(id),
            "url": format!("https://github.com/brzzdev/babysit/issues/9#issuecomment-{id}"),
        })
    }

    fn issue_page(
        variables: &str,
        connection: &str,
        comments: &Value,
    ) -> (String, Result<Output, exec::Error>) {
        let node =
            json!({ "state": "OPEN", "stateChanges": { "nodes": [] }, connection: comments });
        let stdout = replaced(
            include_str!("github/fixtures/issue_poll.http"),
            [("/data/node", node)],
        );
        let variables = format!("-f id={ISSUE_ID}{variables}");
        graphql(ISSUE_POLL_QUERY, &variables, &stdout)
    }

    #[test]
    fn an_edit_to_the_oldest_comment_is_merged_from_the_recently_updated_ones() {
        let known = past_a_page();
        let mut edited = unedited(1000);
        edited["body"] = "edited".into();
        edited["editor"] = edited["author"].clone();
        edited["lastEditedAt"] = "2026-10-19T19:30:00Z".into();
        edited["updatedAt"] = "2026-10-19T19:30:00Z".into();
        let mut overlap: Vec<_> = (1077..1090).rev().map(unedited).collect();
        overlap.extend([edited, unedited(1076), unedited(1075)]);
        let exec = Script::new([
            issue_page(
                " -F comments=false -F recent=true",
                "recent",
                &json!({
                    "nodes": (1090..=1100).rev().map(unedited).collect::<Vec<_>>(),
                    "pageInfo": { "endCursor": "RECENT_1", "hasNextPage": true },
                    "totalCount": 101,
                }),
            ),
            issue_page(
                " -F comments=false -F recent=true -f recentAfter=RECENT_1",
                "recent",
                &json!({
                    "nodes": overlap,
                    "pageInfo": { "endCursor": "RECENT_2", "hasNextPage": true },
                    "totalCount": 101,
                }),
            ),
        ]);

        let polled = GitHub::new(&exec).poll(&issue(), Some(&known), None);

        let bodies = |poll: &Poll| -> Vec<_> {
            let comments = poll.comments.iter();
            comments.map(|comment| comment.body.clone()).collect()
        };
        let (poll, _) = polled.unwrap();
        let mut expected = bodies(&known);
        expected[0] = "edited".to_owned();
        assert_eq!(bodies(&poll), expected);
        assert_eq!(poll.comments[0].editor, Some(brzzdev()));
    }

    #[test]
    fn a_comment_count_the_recent_ones_do_not_explain_walks_every_comment() {
        let exec = Script::new([
            issue_page(
                " -F comments=false -F recent=true",
                "recent",
                &json!({
                    "nodes": (1075..=1101).rev().map(unedited).collect::<Vec<_>>(),
                    "pageInfo": { "endCursor": "RECENT_1", "hasNextPage": true },
                    "totalCount": 101,
                }),
            ),
            issue_page(
                "",
                "comments",
                &json!({
                    "nodes": (1001..=1100).map(unedited).collect::<Vec<_>>(),
                    "pageInfo": { "endCursor": "WALK_1", "hasNextPage": true },
                }),
            ),
            issue_page(
                " -f commentsAfter=WALK_1",
                "comments",
                &json!({
                    "nodes": [unedited(1101)],
                    "pageInfo": { "endCursor": "WALK_2", "hasNextPage": false },
                }),
            ),
        ]);

        let polled = GitHub::new(&exec).poll(&issue(), Some(&past_a_page()), None);

        let (poll, _) = polled.unwrap();
        let ids = poll.comments.iter().map(|comment| comment.id.clone());
        assert!(ids.eq((1001..=1101).map(|id| id.to_string())));
    }

    #[test]
    fn polls_comments_reviews_and_threads_with_bot_logins_suffixed() {
        let poll = poll_with([first_page(include_str!("github/fixtures/poll.http"))]);

        assert_eq!(poll.unwrap(), expected());
    }

    #[test]
    fn pages_every_connection_within_the_poll() {
        let poll = poll_with(paged(include_str!("github/fixtures/thread_comments.http")));

        assert_eq!(poll.unwrap(), expected());
    }

    #[test]
    fn a_head_that_moves_between_pages_fails_the_poll() {
        let moved = include_str!("github/fixtures/thread_comments.http").replace(HEAD, "f00d");

        let failure = poll_with(paged(&moved)).unwrap_err();

        assert!(matches!(failure, Failure::Transient { .. }));
        assert_eq!(
            message(&failure),
            format!("the head moved from {HEAD} to f00d between pages")
        );
    }

    #[test]
    fn a_next_page_without_a_cursor_fails_the_poll() {
        let unfinished = include_str!("github/fixtures/poll_page_1.http")
            .replace(r#""endCursor":"REVIEWS_1""#, r#""endCursor":null"#);

        let failure = poll_with([first_page(&unfinished)]).unwrap_err();

        assert!(matches!(failure, Failure::Transient { .. }));
        assert_eq!(
            message(&failure),
            "the reviews connection has a next page but no cursor"
        );
    }

    #[test]
    fn a_graphql_error_fails_the_poll() {
        let (call, _) = first_page("");
        let stdout = include_str!("github/fixtures/poll_invalid_cursor.http");
        let stderr = "gh: `Y3Vyc29y` does not appear to be a valid cursor.";

        let failure = poll_with([(call, Ok(gh(1, stdout, stderr)))]).unwrap_err();

        assert!(matches!(failure, Failure::Transient { .. }));
        assert!(message(&failure).contains("does not appear to be a valid cursor"));
    }

    #[test]
    fn a_deleted_pull_request_is_target_not_found_naming_the_causes() {
        let failure = poll_failing(include_str!("github/fixtures/poll_not_found.http"));

        assert_eq!(fatal_kind(&failure), ErrorKind::TargetNotFound);
        assert_eq!(
            message(&failure),
            "https://github.com/brzzdev/babysit/pull/30 is gone: deleted, transferred, or no \
             longer visible to gh's account",
        );
    }

    #[test]
    fn a_not_found_error_off_the_targets_own_path_is_transient() {
        let nested = include_str!("github/fixtures/poll.http").replace(
            "]}}}}\n",
            r#"]}}},"errors":[{"type":"NOT_FOUND","path":["node","reviews"],
                "message":"Could not resolve to a node"}]}"#,
        );

        let failure = poll_with([first_page(&nested)]).unwrap_err();

        assert!(matches!(failure, Failure::Transient { .. }));
        assert_eq!(message(&failure), "Could not resolve to a node");
    }

    #[test]
    fn a_thread_gone_mid_poll_is_transient() {
        let failure =
            poll_with(paged(include_str!("github/fixtures/poll_not_found.http"))).unwrap_err();

        assert!(matches!(failure, Failure::Transient { .. }));
        assert_eq!(
            message(&failure),
            format!("review thread {THREAD_ID} vanished")
        );
    }

    #[test]
    fn bad_credentials_and_gh_exit_4_are_auth() {
        let rejected = poll_failing(include_str!("github/fixtures/poll_bad_credentials.http"));
        let (call, _) = first_page("");
        let logged_out = poll_with([(call, Ok(gh(4, "", "gh auth login")))]).unwrap_err();

        assert_eq!(fatal_kind(&rejected), ErrorKind::Auth);
        assert_eq!(fatal_kind(&logged_out), ErrorKind::Auth);
    }

    #[test]
    fn a_forbidden_reply_that_names_no_rate_limit_is_auth() {
        let forbidden = include_str!("github/fixtures/poll_secondary_rate_limit.http").replace(
            "You have exceeded a secondary rate limit",
            "Resource not accessible by integration",
        );

        assert_eq!(fatal_kind(&poll_failing(&forbidden)), ErrorKind::Auth);
    }

    #[test]
    fn empty_stdout_is_transient() {
        let (call, _) = first_page("");
        let stderr = "error connecting to api.github.com";

        let failure = poll_with([(call, Ok(gh(1, "", stderr)))]).unwrap_err();

        assert!(matches!(failure, Failure::Transient { .. }));
        assert_eq!(
            message(&failure),
            "gh printed no HTTP reply: error connecting to api.github.com"
        );
    }

    #[test]
    fn a_call_past_the_call_limit_is_transient() {
        let (call, _) = first_page("");

        let failure =
            poll_with([(call, Err(exec::Error::TimedOut(Limit::CallLimit)))]).unwrap_err();

        assert!(matches!(failure, Failure::Transient { .. }));
        assert_eq!(message(&failure), "gh did not answer within 60s");
    }

    #[test]
    fn a_server_error_is_transient_and_carries_its_retry_after() {
        let failure = poll_failing(include_str!("github/fixtures/poll_unavailable.http"));

        assert_eq!(
            transient_hints(&failure).retry_after,
            Some(Duration::from_secs(90))
        );
    }

    #[test]
    fn a_graphql_rate_limit_waits_for_the_quota_reset() {
        let failure = poll_failing(include_str!("github/fixtures/poll_rate_limited.http"));

        assert_eq!(
            rate_limit_hints(&failure),
            Hints {
                reset: Some(UNIX_EPOCH + Duration::from_secs(1_792_528_442)),
                ..Hints::default()
            }
        );
    }

    #[test]
    fn a_secondary_rate_limit_waits_for_its_retry_after() {
        let failure = poll_failing(include_str!(
            "github/fixtures/poll_secondary_rate_limit.http"
        ));

        assert_eq!(rate_limit_hints(&failure), retry_after(120));
    }

    #[test]
    fn a_secondary_rate_limit_on_a_200_is_a_rate_limit() {
        let ok = include_str!("github/fixtures/poll_secondary_rate_limit.http")
            .replace("HTTP/2.0 403 Forbidden", "HTTP/2.0 200 OK");
        let (call, _) = first_page("");

        let failure = poll_with([(call, Ok(gh(0, &ok, "")))]).unwrap_err();

        assert_eq!(rate_limit_hints(&failure), retry_after(120));
    }

    #[test]
    fn a_transient_graphql_error_keeps_the_replys_retry_after() {
        let stdout = include_str!("github/fixtures/poll_invalid_cursor.http").replacen(
            "\r\n",
            "\r\nRetry-After: 90\r\n",
            1,
        );

        let failure = poll_failing(&stdout);

        assert_eq!(transient_hints(&failure), retry_after(90));
    }

    #[test]
    fn an_undecodable_reply_keeps_its_retry_after() {
        let garbled = include_str!("github/fixtures/poll.http")
            .replacen('\n', "\nRetry-After: 90\n", 1)
            .replace(r#"{"data":"#, r#"{"data""#);

        let failure = poll_with([first_page(&garbled)]).unwrap_err();

        assert_eq!(transient_hints(&failure), retry_after(90));
    }

    #[test]
    fn a_later_page_failing_keeps_the_earlier_pages_pacing() {
        let slower = include_str!("github/fixtures/poll_page_1.http").replacen(
            '\n',
            "\nX-Poll-Interval: 60\n",
            1,
        );

        let failure = poll_with([
            first_page(&slower),
            second_page(include_str!("github/fixtures/poll_unavailable.http"), 1),
        ])
        .unwrap_err();

        assert_eq!(
            transient_hints(&failure),
            Hints {
                poll_interval: Some(Duration::from_secs(60)),
                ..retry_after(90)
            }
        );
    }

    #[test]
    fn a_poll_that_spends_the_quota_is_still_a_poll() {
        let spent = include_str!("github/fixtures/poll.http")
            .replace("X-Ratelimit-Remaining: 4962", "X-Ratelimit-Remaining: 0");

        let (poll, hints) = poll_hinted([first_page(&spent)]).unwrap();

        assert_eq!(poll, expected());
        assert_eq!(
            hints.reset,
            Some(UNIX_EPOCH + Duration::from_secs(1_792_526_402))
        );
    }

    #[test]
    fn a_dismissed_review_carries_its_dismisser_and_time() {
        let dismissed = include_str!("github/fixtures/poll.http")
            .replace(
                &format!(r#""id":"{GITAR_ID}"}},"state":"COMMENTED""#),
                &format!(r#""id":"{GITAR_ID}"}},"state":"DISMISSED""#),
            )
            .replace(
                r#""nodes":[]},"reviews""#,
                r#""nodes":[{"actor":{"__typename":"User","login":"brzzdev",
                    "id":"MDQ6VXNlcjE1Njg3NDUw"},"createdAt":"2026-10-20T19:30:00Z",
                    "review":{"fullDatabaseId":"5590011214","state":"DISMISSED"}}]},"reviews""#,
            );

        let poll = poll_with([first_page(&dismissed)]).unwrap();

        let mut withdrawn = expected();
        withdrawn.reviews[1].state = ReviewState::Dismissed;
        withdrawn.reviews[1].withdrawn_at = Some("2026-10-20T19:30:00Z".to_owned());
        withdrawn.reviews[1].withdrawn_by = Some(brzzdev());
        assert_eq!(poll, withdrawn);
    }

    #[test]
    fn a_conflict_beats_being_behind_and_unknown_is_still_computing() {
        let read = |mergeable: &str, status: &str| {
            let fixture = include_str!("github/fixtures/poll.http").replace(
                r#""mergeable":"UNKNOWN","mergeStateStatus":"UNKNOWN""#,
                &format!(r#""mergeable":"{mergeable}","mergeStateStatus":"{status}""#),
            );
            poll_with([first_page(&fixture)]).unwrap().merge
        };

        assert_eq!(
            [
                read("MERGEABLE", "CLEAN"),
                read("MERGEABLE", "BLOCKED"),
                read("MERGEABLE", "BEHIND"),
                read("CONFLICTING", "BEHIND"),
                read("CONFLICTING", "DIRTY"),
                read("CONFLICTING", "UNKNOWN"),
                read("MERGEABLE", "UNKNOWN"),
            ],
            [
                Some(Merge::Clean),
                Some(Merge::Clean),
                Some(Merge::Behind),
                Some(Merge::Conflicted),
                Some(Merge::Conflicted),
                Some(Merge::Conflicted),
                None,
            ],
        );
    }

    #[test]
    fn a_head_the_base_requires_to_be_up_to_date_is_behind() {
        let stdout = include_str!("github/fixtures/poll_behind.http");

        assert_eq!(
            poll_with([first_page(stdout)]).unwrap().merge,
            Some(Merge::Behind)
        );
    }

    #[test]
    fn closing_and_reopening_are_attributed_to_their_timeline_events() {
        let read = |state: &str, event: &str| {
            let fixture = include_str!("github/fixtures/poll.http")
                .replace(r#""state":"MERGED""#, &format!(r#""state":"{state}""#))
                .replace(r#""ClosedEvent""#, &format!(r#""{event}""#));
            let poll = poll_with([first_page(&fixture)]).unwrap();
            (poll.state, poll.state_changed_at, poll.state_changed_by)
        };
        let changed = |state| (state, Some(MERGED_AT.to_owned()), Some(brzzdev()));

        assert_eq!(read("CLOSED", "ClosedEvent"), changed(TargetState::Closed));
        assert_eq!(read("OPEN", "ReopenedEvent"), changed(TargetState::Open));
        assert_eq!(
            read("CLOSED", "ReopenedEvent"),
            (TargetState::Closed, None, None)
        );
    }

    #[test]
    fn an_app_resolving_a_thread_is_a_bot() {
        let resolved_by_app = include_str!("github/fixtures/poll.http").replace(
            r#""resolvedBy":{"__typename":"User","login":"brzzdev","#,
            r#""resolvedBy":{"__typename":"User","login":"github-advanced-security[bot]","#,
        );

        let poll = poll_with([first_page(&resolved_by_app)]).unwrap();

        let resolver = poll.threads[0].resolved_by.as_ref().unwrap();
        assert_eq!(
            (resolver.login.as_str(), resolver.bot),
            ("github-advanced-security[bot]", Some(true))
        );
    }

    #[test]
    fn a_pending_review_and_its_draft_comments_are_left_out() {
        let drafted = include_str!("github/fixtures/poll.http")
            .replace(
                &format!(r#""id":"{GITAR_ID}"}},"state":"COMMENTED""#),
                &format!(r#""id":"{GITAR_ID}"}},"state":"PENDING""#),
            )
            .replace(
                r#""fullDatabaseId":"5590011214","state":"COMMENTED""#,
                r#""fullDatabaseId":"5590011214","state":"PENDING""#,
            );

        let poll = poll_with([first_page(&drafted)]).unwrap();

        let mut submitted = expected();
        submitted.reviews.pop();
        submitted.threads[0].comments.pop();
        assert_eq!(poll, submitted);
    }

    #[test]
    fn reads_the_viewers_account_id() {
        let exec = Script::new([(
            format!("gh api -i --hostname github.com graphql -f query={VIEWER_QUERY}"),
            Ok(gh(0, include_str!("github/fixtures/viewer.http"), "")),
        )]);

        let viewer = GitHub::new(&exec).viewer("github.com", None);

        assert_eq!(viewer.unwrap().0, BRZZDEV_ID);
    }

    #[test]
    fn a_call_killed_at_the_deadline_times_out() {
        let failure = resolve_with(Err(exec::Error::TimedOut(Limit::Deadline))).unwrap_err();

        assert!(matches!(failure, Failure::TimedOut));
    }

    #[test]
    fn a_missing_gh_is_cli_missing() {
        let failure =
            resolve_with(Err(exec::Error::Io(io::ErrorKind::NotFound.into()))).unwrap_err();

        assert_eq!(fatal_kind(&failure), ErrorKind::CliMissing);
    }

    /// The recorded poll `fixture` with the value at each JSON pointer replaced.
    fn replaced<'a>(
        fixture: &str,
        replacements: impl IntoIterator<Item = (&'a str, Value)>,
    ) -> String {
        let (headers, body) = fixture.trim_end().rsplit_once('\n').unwrap();
        let mut body: Value = serde_json::from_str(body).unwrap();
        for (pointer, value) in replacements {
            *body.pointer_mut(pointer).unwrap() = value;
        }
        format!("{headers}\n{body}")
    }

    /// The recorded poll with its base's required set replaced by `base`, and its head's
    /// `statusCheckRollup` by `rollup`.
    fn with_ci(base: Value, rollup: Value) -> String {
        replaced(
            include_str!("github/fixtures/poll.http"),
            [
                ("/data/node/baseRef", base),
                (
                    "/data/node/commits/nodes/0/commit/statusCheckRollup",
                    rollup,
                ),
            ],
        )
    }

    /// The recorded poll on an unprotected base, with its head's rollup replaced by `rollup`.
    fn with_rollup(rollup: Value) -> String {
        with_ci(protected(&[], &json!([])), rollup)
    }

    /// A base requiring `classic` through branch protection and `ruleset` through a ruleset.
    fn protected(classic: &[&str], ruleset: &Value) -> Value {
        json!({
            "refUpdateRule": { "requiredStatusCheckContexts": classic },
            "rules": {
                "pageInfo": { "hasNextPage": false, "endCursor": "MQ" },
                "nodes": [
                    { "parameters": null },
                    { "parameters": { "requiredStatusChecks": ruleset } },
                ],
            },
        })
    }

    const ACTIONS_APP_ID: u64 = 15_368;
    const CODECOV_APP_ID: u64 = 254;

    fn check_run(name: &str, status: &str, conclusion: Option<&str>, app: u64) -> Value {
        json!({
            "__typename": "CheckRun",
            "checkSuite": { "app": { "databaseId": app }, "workflowRun": null },
            "conclusion": conclusion, "databaseId": 1, "detailsUrl": null,
            "isRequired": false, "name": name, "status": status,
        })
    }

    /// `run` flagged required, as GitHub flags a check the base requires.
    fn required(mut run: Value) -> Value {
        run["isRequired"] = json!(true);
        run
    }

    fn rollup(state: &str, contexts: &Value) -> Value {
        json!({
            "state": state,
            "contexts": {
                "pageInfo": { "hasNextPage": false, "endCursor": "MQ" },
                "nodes": contexts,
            },
        })
    }

    fn ci_of(stdout: &str) -> Option<Ci> {
        poll_with([first_page(stdout)]).unwrap().ci
    }

    #[test]
    fn judges_each_check_on_its_latest_attempt_and_decides_on_the_required_ones() {
        let run = |id: u64, event: &str, conclusion: Option<&str>, status: &str| {
            json!({
                "__typename": "CheckRun",
                "checkSuite": {
                    "app": { "databaseId": ACTIONS_APP_ID },
                    "workflowRun": {
                        "event": event, "workflow": { "databaseId": 390_459_010 },
                    },
                },
                "conclusion": conclusion,
                "databaseId": id, "detailsUrl": format!("https://example.com/job/{id}"),
                "isRequired": true, "name": "test", "status": status,
            })
        };
        let contexts = json!([
            run(99, "push", Some("FAILURE"), "COMPLETED"),
            run(100, "pull_request", Some("FAILURE"), "COMPLETED"),
            run(101, "pull_request", None, "IN_PROGRESS"),
            {
                "__typename": "CheckRun",
                "checkSuite": { "app": { "databaseId": CODECOV_APP_ID }, "workflowRun": null },
                "conclusion": "FAILURE", "databaseId": 200,
                "detailsUrl": "https://codecov.io/1", "isRequired": false, "name": "codecov",
                "status": "COMPLETED",
            },
            {
                "__typename": "StatusContext", "context": "ci/deploy", "isRequired": true,
                "state": "EXPECTED", "targetUrl": null,
            },
        ]);

        let ci = ci_of(&with_rollup(rollup("FAILURE", &contexts)));

        assert_eq!(
            ci,
            Some(Ci {
                checks: vec![
                    Check {
                        assessment: Assessment::Failed,
                        conclusion: "failure".to_owned(),
                        deciding: true,
                        job_id: Some("99".to_owned()),
                        name: "test".to_owned(),
                        url: Some("https://example.com/job/99".to_owned()),
                    },
                    Check {
                        assessment: Assessment::Pending,
                        conclusion: "in_progress".to_owned(),
                        deciding: true,
                        job_id: Some("101".to_owned()),
                        name: "test".to_owned(),
                        url: Some("https://example.com/job/101".to_owned()),
                    },
                    Check {
                        assessment: Assessment::Failed,
                        conclusion: "failure".to_owned(),
                        deciding: false,
                        job_id: None,
                        name: "codecov".to_owned(),
                        url: Some("https://codecov.io/1".to_owned()),
                    },
                    Check {
                        assessment: Assessment::Waiting,
                        conclusion: "expected".to_owned(),
                        deciding: true,
                        job_id: None,
                        name: "ci/deploy".to_owned(),
                        url: None,
                    },
                ],
                required_known: true,
            }),
        );
    }

    #[test]
    fn a_fresh_head_has_no_ci_yet_reads_clean() {
        let stdout = include_str!("github/fixtures/poll_fresh_head.http");

        let poll = poll_with([first_page(stdout)]).unwrap();

        assert_eq!(poll.ci, None);
        assert_eq!(poll.merge, Some(Merge::Clean));
    }

    #[test]
    fn a_latest_commit_other_than_the_head_has_no_ci() {
        let behind = include_str!("github/fixtures/poll.http")
            .replace(&format!(r#""oid":"{HEAD}""#), r#""oid":"f00d""#);

        assert_eq!(ci_of(&behind), None);
    }

    #[test]
    fn an_expected_rollup_naming_no_check_leaves_the_required_set_unknown() {
        let contexts = json!([{
            "__typename": "StatusContext", "context": "lint", "isRequired": false,
            "state": "SUCCESS", "targetUrl": null,
        }]);

        let ci = ci_of(&with_rollup(rollup("EXPECTED", &contexts))).unwrap();

        assert!(!ci.required_known);
        assert!(ci.checks[0].deciding);
    }

    const SANDBOX: &str = "https://github.com/brzzdev/babysit-sandbox/pull/1";
    const SANDBOX_ID: &str = "PR_kwDOVSJOoc8AAAABJxuGIQ";

    /// The sandbox's CI, where `check` passed and the required `never-reports` never reported.
    fn sandbox_ci(stdout: &str) -> Ci {
        poll_sandbox(stdout).ci.unwrap()
    }

    #[test]
    fn a_required_check_that_never_reports_holds_green_back_under_a_ruleset() {
        let ci = sandbox_ci(include_str!("github/fixtures/poll_required_ruleset.http"));

        assert!(!ci.required_known);
        assert_eq!(ci.colour(), None);
    }

    /// Recorded as an admin the protection doesn't bind, so only `branchProtectionRule` lists it.
    #[test]
    fn a_required_check_that_never_reports_holds_green_back_under_classic_protection() {
        let admin = include_str!("github/fixtures/poll_required_classic.http");
        let member = replaced(
            admin,
            [
                ("/data/node/baseRef/branchProtectionRule", Value::Null),
                (
                    "/data/node/baseRef/refUpdateRule/requiredStatusCheckContexts",
                    json!(["check", "never-reports"]),
                ),
            ],
        );

        for stdout in [admin, &member] {
            let ci = sandbox_ci(stdout);
            assert!(!ci.required_known);
            assert_eq!(ci.colour(), None);
        }
    }

    #[test]
    fn a_required_check_missing_from_either_source_holds_green_back() {
        let passed = json!([required(check_run(
            "check",
            "COMPLETED",
            Some("SUCCESS"),
            ACTIONS_APP_ID
        ))]);
        let colour = |base| {
            ci_of(&with_ci(base, rollup("SUCCESS", &passed)))
                .unwrap()
                .colour()
        };
        let check = json!([{ "context": "check", "integrationId": ACTIONS_APP_ID }]);
        let never_reports = json!([{ "context": "never-reports", "integrationId": null }]);

        assert_eq!(colour(protected(&[], &check)), Some(Colour::Green));
        assert_eq!(colour(protected(&[], &never_reports)), None);
        assert_eq!(colour(protected(&["never-reports"], &json!([]))), None);
        assert_eq!(colour(protected(&["check"], &never_reports)), None);
        assert_eq!(colour(protected(&["never-reports"], &check)), None);
    }

    #[test]
    fn a_required_check_from_another_app_has_not_reported() {
        let contexts = json!([check_run(
            "check",
            "COMPLETED",
            Some("SUCCESS"),
            CODECOV_APP_ID
        )]);
        let base = protected(
            &[],
            &json!([{ "context": "check", "integrationId": ACTIONS_APP_ID }]),
        );

        let ci = ci_of(&with_ci(base, rollup("SUCCESS", &contexts))).unwrap();

        assert!(!ci.required_known);
        assert_eq!(ci.colour(), None);
    }

    /// A non-admin sees classic requirements without their apps, as `refUpdateRule` names none.
    #[test]
    fn a_classic_check_from_another_app_has_not_reported_for_a_non_admin() {
        let test = required(check_run(
            "test",
            "COMPLETED",
            Some("SUCCESS"),
            ACTIONS_APP_ID,
        ));
        let run = check_run("build", "COMPLETED", Some("SUCCESS"), CODECOV_APP_ID);
        let status = json!({
            "__typename": "StatusContext", "context": "build", "isRequired": false,
            "state": "SUCCESS", "targetUrl": null,
        });

        for build in [run, status] {
            let contexts = json!([build, test]);
            let base = protected(&["build", "test"], &json!([]));

            let ci = ci_of(&with_ci(base, rollup("SUCCESS", &contexts))).unwrap();

            assert!(!ci.required_known);
            assert_eq!(ci.colour(), None);
        }
    }

    /// As vercel/vercel requires its `Vercel` status, posted by the Vercel app.
    #[test]
    fn a_status_meets_an_app_pinned_requirement_once_github_flags_it_required() {
        let colour = |is_required: bool| {
            let contexts = json!([{
                "__typename": "StatusContext", "context": "Vercel", "isRequired": is_required,
                "state": "SUCCESS", "targetUrl": null,
            }]);
            let base = protected(
                &[],
                &json!([{ "context": "Vercel", "integrationId": 8329 }]),
            );
            ci_of(&with_ci(base, rollup("SUCCESS", &contexts)))
                .unwrap()
                .colour()
        };

        assert_eq!(colour(true), Some(Colour::Green));
        assert_eq!(colour(false), None);
    }

    #[test]
    fn with_every_required_check_missing_a_failed_check_only_warns() {
        let contexts = json!([check_run(
            "codecov",
            "COMPLETED",
            Some("FAILURE"),
            CODECOV_APP_ID
        )]);
        let base = protected(&["never-reports"], &json!([]));

        let ci = ci_of(&with_ci(base, rollup("FAILURE", &contexts))).unwrap();

        assert!(!ci.checks[0].deciding);
        assert_eq!(ci.colour(), None);
    }

    #[test]
    fn a_required_check_yet_to_report_leaves_an_approval_gates_amber() {
        let contexts = json!([required(check_run("gate", "WAITING", None, ACTIONS_APP_ID))]);
        let base = protected(&["gate", "after"], &json!([]));

        let ci = ci_of(&with_ci(base, rollup("PENDING", &contexts))).unwrap();

        assert_eq!(ci.colour(), Some(Colour::Amber));
    }

    #[test]
    fn a_deleted_base_leaves_the_required_set_unknown() {
        let passed = json!([check_run(
            "test",
            "COMPLETED",
            Some("SUCCESS"),
            ACTIONS_APP_ID
        )]);

        let ci = ci_of(&with_ci(Value::Null, rollup("SUCCESS", &passed))).unwrap();

        assert!(!ci.required_known);
    }

    const HELD_RUN_URL: &str = "https://github.com/cli/cli/actions/runs/39640741606";

    /// A GitHub Actions suite on the head with `runs` check runs, as recorded on `cli/cli`.
    fn suite(conclusion: &str, runs: u64) -> Value {
        json!({
            "checkRuns": { "totalCount": runs },
            "conclusion": conclusion,
            "workflowRun": {
                "url": HELD_RUN_URL,
                "workflow": { "name": "Unit and Integration Tests" },
            },
        })
    }

    fn with_suites(base: Value, rollup: &Value, suites: &Value) -> String {
        let commit = json!({
            "checkSuites": {
                "pageInfo": { "hasNextPage": false, "endCursor": "MQ" },
                "nodes": suites,
            },
            "oid": HEAD,
            "statusCheckRollup": rollup,
        });
        replaced(
            include_str!("github/fixtures/poll.http"),
            [
                ("/data/node/baseRef", base),
                ("/data/node/commits/nodes/0/commit", commit),
            ],
        )
    }

    fn passed(name: &str) -> Value {
        check_run(name, "COMPLETED", Some("SUCCESS"), ACTIONS_APP_ID)
    }

    #[test]
    fn a_held_workflow_holds_ci_amber_beside_a_passing_check() {
        let contexts = json!([passed("Netlify")]);
        let suites = json!([suite("ACTION_REQUIRED", 0)]);
        let base = protected(&[], &json!([]));

        let ci = ci_of(&with_suites(base, &rollup("SUCCESS", &contexts), &suites)).unwrap();

        assert_eq!(ci.colour(), Some(Colour::Amber));
        assert_eq!(
            ci.checks[1],
            Check {
                assessment: Assessment::Waiting,
                conclusion: "action_required".to_owned(),
                deciding: true,
                job_id: None,
                name: "Unit and Integration Tests".to_owned(),
                url: Some(HELD_RUN_URL.to_owned()),
            },
        );
    }

    #[test]
    fn a_held_workflow_alone_is_ci_that_settles_amber() {
        let suites = json!([suite("ACTION_REQUIRED", 0)]);

        let ci = ci_of(&with_suites(
            protected(&[], &json!([])),
            &Value::Null,
            &suites,
        ));

        assert_eq!(ci.unwrap().colour(), Some(Colour::Amber));
    }

    #[test]
    fn a_held_workflow_decides_until_every_required_check_is_known_to_have_reported() {
        let suites = json!([suite("ACTION_REQUIRED", 0)]);
        let contexts = json!([required(passed("test"))]);
        let colour = |base: Value| {
            ci_of(&with_suites(base, &rollup("SUCCESS", &contexts), &suites))
                .unwrap()
                .colour()
        };

        assert_eq!(
            colour(protected(&["test", "lint"], &json!([]))),
            Some(Colour::Amber)
        );
        assert_eq!(colour(Value::Null), Some(Colour::Amber));
        assert_eq!(
            colour(protected(&["test"], &json!([]))),
            Some(Colour::Green)
        );
    }

    #[test]
    fn an_approved_suite_is_judged_by_its_check_runs_alone() {
        let contexts = json!([passed("test")]);
        let suites = json!([suite("ACTION_REQUIRED", 3), suite("SUCCESS", 0)]);
        let base = protected(&[], &json!([]));

        let ci = ci_of(&with_suites(base, &rollup("SUCCESS", &contexts), &suites)).unwrap();

        assert_eq!(ci.checks.len(), 1);
    }

    /// Recorded while `gate` awaited approval: `after` (`needs: gate`) is absent from the rollup.
    #[test]
    fn a_job_held_behind_an_approval_is_not_listed_so_amber_settles() {
        let job = |id: u64, name: &str, status: &str, conclusion: Option<&str>| {
            json!({
                "__typename": "CheckRun",
                "checkSuite": {
                    "app": { "databaseId": ACTIONS_APP_ID },
                    "workflowRun": {
                        "databaseId": 39_494_970_229_u64, "event": "pull_request",
                        "workflow": { "databaseId": 391_007_203 },
                    },
                },
                "conclusion": conclusion, "databaseId": id,
                "detailsUrl": format!(
                    "https://github.com/brzzdev/babysit/actions/runs/39494970229/job/{id}"
                ),
                "isRequired": false, "name": name, "status": status,
            })
        };
        let contexts = json!([
            job(118_877_549_516, "gate", "WAITING", None),
            job(118_877_548_782, "independent", "COMPLETED", Some("SUCCESS")),
        ]);

        let ci = ci_of(&with_rollup(rollup("PENDING", &contexts))).unwrap();

        assert_eq!(ci.colour(), Some(Colour::Amber));
    }

    #[test]
    fn maps_every_github_row_of_the_colour_table() {
        use Assessment::{Failed, Passed, Pending, Waiting};
        let completed = |conclusion| check_run_assessment("COMPLETED", Some(conclusion));
        for (conclusion, assessment) in [
            ("ACTION_REQUIRED", Waiting),
            ("CANCELLED", Failed),
            ("FAILURE", Failed),
            ("NEUTRAL", Passed),
            ("SKIPPED", Passed),
            ("STALE", Waiting),
            ("STARTUP_FAILURE", Failed),
            ("SUCCESS", Passed),
            ("TIMED_OUT", Failed),
        ] {
            assert_eq!(completed(conclusion), assessment, "{conclusion}");
        }
        for (status, assessment) in [
            ("COMPLETED", Pending),
            ("IN_PROGRESS", Pending),
            ("PENDING", Pending),
            ("QUEUED", Pending),
            ("REQUESTED", Pending),
            ("WAITING", Waiting),
        ] {
            assert_eq!(check_run_assessment(status, None), assessment, "{status}");
        }
        for (state, assessment) in [
            ("ERROR", Failed),
            ("EXPECTED", Waiting),
            ("FAILURE", Failed),
            ("PENDING", Pending),
            ("SUCCESS", Passed),
        ] {
            assert_eq!(status_assessment(state), assessment, "{state}");
        }
    }

    fn replay(first: &str, rest: &[&str]) -> Vec<Vec<String>> {
        let poll = |stdout| poll_with([first_page(stdout)]).unwrap();
        diff::steps(
            poll(first),
            rest.iter().map(|stdout| poll(stdout)).collect(),
        )
    }

    #[test]
    fn a_live_review_conversation_wakes_on_each_step_and_a_minimise_is_invisible() {
        let kinds = replay(
            include_str!("github/fixtures/poll_green.http"),
            &[
                include_str!("github/fixtures/poll_commented.http"),
                include_str!("github/fixtures/poll_comment_minimised.http"),
                include_str!("github/fixtures/poll_bot_approved.http"),
                include_str!("github/fixtures/poll_thread_opened.http"),
                include_str!("github/fixtures/poll_thread_resolved.http"),
            ],
        );

        assert_eq!(
            kinds,
            [
                vec!["comment.created"],
                vec![],
                vec!["review.submitted"],
                vec!["review.submitted", "thread.opened"],
                vec!["thread.resolved"],
            ],
        );
        let stdout = include_str!("github/fixtures/poll_bot_approved.http");
        let approver = poll_with([first_page(stdout)]).unwrap().reviews[0]
            .actor
            .clone();
        assert_eq!(
            approver.map(|actor| (actor.login, actor.bot)),
            Some(("github-actions[bot]".to_owned(), Some(true))),
        );
    }

    #[test]
    fn a_pull_request_settles_red_then_green_across_pushes() {
        let kinds = replay(
            include_str!("github/fixtures/poll_thread_resolved.http"),
            &[
                include_str!("github/fixtures/poll_red_pending.http"),
                include_str!("github/fixtures/poll_red.http"),
                include_str!("github/fixtures/poll_green_pending.http"),
                include_str!("github/fixtures/poll_green_again.http"),
            ],
        );

        assert_eq!(
            kinds,
            [
                vec!["head.pushed"],
                vec!["ci.settled Red"],
                vec!["head.pushed"],
                vec!["ci.settled Green"],
            ],
        );
    }

    const WORKED_LOOP_RULES: [&str; 3] =
        ["thread.* actor=@human", "ci.settled colour=red", "state.*"];

    fn sandbox() -> Target {
        Target {
            forge_id: SANDBOX_ID.to_owned(),
            url: SANDBOX.to_owned(),
            ..polled()
        }
    }

    fn poll_sandbox(stdout: &str) -> Poll {
        let exec = Script::new([graphql(POLL_QUERY, &format!("-f id={SANDBOX_ID}"), stdout)]);
        GitHub::new(&exec).poll(&sandbox(), None, None).unwrap().0
    }

    /// The live pull request's baseline, then each later poll's events and the snapshot it leaves.
    fn sandbox_steps() -> (Snapshot, Vec<(Vec<diff::Event>, Snapshot)>) {
        let first = poll_sandbox(include_str!("github/fixtures/poll_green.http"));
        let rest = [
            include_str!("github/fixtures/poll_commented.http"),
            include_str!("github/fixtures/poll_comment_minimised.http"),
            include_str!("github/fixtures/poll_bot_approved.http"),
            include_str!("github/fixtures/poll_thread_opened.http"),
            include_str!("github/fixtures/poll_thread_resolved.http"),
            include_str!("github/fixtures/poll_red_pending.http"),
            include_str!("github/fixtures/poll_red.http"),
            include_str!("github/fixtures/poll_green_pending.http"),
            include_str!("github/fixtures/poll_green_again.http"),
        ];
        (
            Snapshot::first(first.clone(), UNIX_EPOCH),
            diff::replay(first, rest.into_iter().map(poll_sandbox).collect()),
        )
    }

    fn wakes(event: &diff::Event) -> bool {
        let on = WORKED_LOOP_RULES.map(|rule| rule::parse(rule).unwrap());
        rule::wakes(&on, &[], rule::Unruled::Every, event, None)
    }

    fn printed(envelope: &Envelope) -> String {
        let mut out = Vec::new();
        envelope.write(&mut out).unwrap();
        json_block(&out)
    }

    #[test]
    fn the_usage_reference_examples_are_what_babysit_prints() {
        let sandbox = sandbox();
        let (_, mut steps) = sandbox_steps();
        let mut woke = |table_step: usize| {
            let (events, snapshot) = &mut steps[table_step - 1];
            let events = std::mem::take(events)
                .into_iter()
                .filter(wakes)
                .map(|seen| envelope::Event {
                    seen,
                    target: SANDBOX.to_owned(),
                    observed_at: "2026-10-21T11:13:02Z".to_owned(),
                    truncated: false,
                })
                .collect();
            Envelope {
                events,
                targets: vec![Summary::new(&sandbox, snapshot)],
                ..Envelope::ended(Outcome::Woke)
            }
        };
        let issue_exec = Script::new([graphql(
            ISSUE_POLL_QUERY,
            &format!("-f id={ISSUE_ID}"),
            include_str!("github/fixtures/issue_poll.http"),
        )]);
        let (issue_poll, _) = GitHub::new(&issue_exec).poll(&issue(), None, None).unwrap();
        let ci_running = poll_sandbox(include_str!("github/fixtures/poll_red_pending.http"));
        let ci_settled = poll_sandbox(include_str!("github/fixtures/poll_green.http"));
        let not_found = resolve_with(Ok(gh(
            1,
            include_str!("github/fixtures/resolve_not_found.http"),
            "gh: Not Found (HTTP 404)",
        )))
        .unwrap_err();
        let examples = [
            ("woke-thread", woke(4)),
            ("woke-red", woke(7)),
            (
                "timed-out",
                Envelope {
                    targets: vec![
                        Summary::new(&issue(), &Snapshot::first(issue_poll, UNIX_EPOCH)),
                        Summary::new(&sandbox, &Snapshot::first(ci_running, UNIX_EPOCH)),
                    ],
                    ..Envelope::ended(Outcome::TimedOut)
                },
            ),
            (
                "met",
                Envelope {
                    targets: vec![Summary::new(
                        &sandbox,
                        &Snapshot::first(ci_settled, UNIX_EPOCH),
                    )],
                    ..Envelope::ended(Outcome::Met)
                },
            ),
            (
                "error",
                Envelope::from_failure(
                    not_found,
                    "https://github.com/brzzdev/babysit-sandbox/pull/9",
                ),
            ),
        ];

        for (name, envelope) in examples {
            assert_eq!(checked_in_usage(name), printed(&envelope), "{name}");
        }
    }

    #[test]
    fn the_readme_wake_is_the_usage_reference_wake() {
        assert!(README.contains(checked_in_usage("woke-thread")));
    }

    #[test]
    fn the_usage_reference_worked_loop_wakes_on_a_human_thread_and_red_ci_alone() {
        let documented: Vec<(String, &str)> = checked_in_usage("worked-loop")
            .lines()
            .skip(2)
            .map(|row| {
                let cells: Vec<_> = row.split('|').map(str::trim).collect();
                let [_, _step, _what_happened, events, wakes, _] = cells[..] else {
                    panic!("{row}");
                };
                (events.to_owned(), wakes)
            })
            .collect();

        let replayed: Vec<(String, &str)> = sandbox_steps()
            .1
            .iter()
            .map(|(events, _)| {
                let listed: Vec<_> = events
                    .iter()
                    .map(|event| match &event.detail {
                        diff::Detail::CiSettled(diff::CiReport { colour, .. }) => {
                            let colour = serde_json::to_value(colour).unwrap();
                            format!("`ci.settled` ({})", colour.as_str().unwrap())
                        }
                        detail => format!("`{}`", detail.kind()),
                    })
                    .collect();
                let listed = if listed.is_empty() {
                    "none".to_owned()
                } else {
                    listed.join(", ")
                };
                let woke = if events.iter().any(wakes) {
                    "yes"
                } else {
                    "no"
                };
                (listed, woke)
            })
            .collect();

        assert_eq!(documented, replayed);
    }
}
