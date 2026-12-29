use std::error::Error;

use agent_supervisor_domain::{
    ActorId, CiConclusion, CiRun, CiStatus, Comment, CommentThread, ExternalId, Forge,
    NonEmptyText, PullRequest, PullRequestInput, PullRequestNumber, PullRequestState,
    PullRequestTask, RepositoryId, Review, ReviewDecision, Timestamp,
};

use super::sha;

pub(crate) struct PrBuilder {
    repository: String,
    number: u64,
    title: String,
    author: String,
    state: PullRequestState,
    is_draft: bool,
    head: char,
    updated_at: Timestamp,
    ci_runs: Vec<CiRun>,
    reviews: Vec<Review>,
    comments: Vec<Comment>,
    threads: Vec<CommentThread>,
    tasks: Vec<PullRequestTask>,
}

impl PrBuilder {
    pub(crate) fn open(number: u64, head: char, updated_at: Timestamp) -> Self {
        Self {
            repository: "acme/service".to_owned(),
            number,
            title: format!("PR #{number}"),
            author: "seb".to_owned(),
            state: PullRequestState::Open,
            is_draft: false,
            head,
            updated_at,
            ci_runs: Vec::new(),
            reviews: Vec::new(),
            comments: Vec::new(),
            threads: Vec::new(),
            tasks: Vec::new(),
        }
    }

    pub(crate) fn repository(mut self, repository: &str) -> Self {
        repository.clone_into(&mut self.repository);
        self
    }

    pub(crate) fn title(mut self, title: &str) -> Self {
        title.clone_into(&mut self.title);
        self
    }

    pub(crate) fn author(mut self, author: &str) -> Self {
        author.clone_into(&mut self.author);
        self
    }

    pub(crate) const fn state(mut self, state: PullRequestState) -> Self {
        self.state = state;
        self
    }

    pub(crate) const fn draft(mut self, is_draft: bool) -> Self {
        self.is_draft = is_draft;
        self
    }

    pub(crate) fn ci(mut self, run: CiRun) -> Self {
        self.ci_runs.push(run);
        self
    }

    pub(crate) fn review(mut self, review: Review) -> Self {
        self.reviews.push(review);
        self
    }

    pub(crate) fn comment(mut self, comment: Comment) -> Self {
        self.comments.push(comment);
        self
    }

    pub(crate) fn thread(mut self, thread: CommentThread) -> Self {
        self.threads.push(thread);
        self
    }

    pub(crate) fn task(mut self, task: PullRequestTask) -> Self {
        self.tasks.push(task);
        self
    }

    pub(crate) fn build(self) -> Result<PullRequest, Box<dyn Error>> {
        Ok(PullRequest::new(PullRequestInput {
            forge: Forge::Github,
            repository: RepositoryId::parse(self.repository)?,
            number: PullRequestNumber::new(self.number)?,
            title: NonEmptyText::parse(self.title)?,
            source_branch: None,
            destination_branch: None,
            state: self.state,
            is_draft: self.is_draft,
            head_sha: sha(self.head)?,
            merge_commit_sha: None,
            author: ActorId::parse(self.author)?,
            updated_at: self.updated_at,
            ci_runs: self.ci_runs,
            reviews: self.reviews,
            requested_reviewers: None,
            reviewer_assignments: None,
            review_viewer: None,
            comments: self.comments,
            threads: self.threads,
            tasks: self.tasks,
        })?)
    }
}

pub(crate) fn ci_run(
    id: &str,
    name: &str,
    attempt: u32,
    status: CiStatus,
    conclusion: Option<CiConclusion>,
    updated_at: Option<Timestamp>,
) -> Result<CiRun, Box<dyn Error>> {
    Ok(CiRun::new(
        ExternalId::parse(id)?,
        NonEmptyText::parse(name)?,
        attempt,
        status,
        conclusion,
        updated_at,
    )?)
}

pub(crate) fn comment(id: &str, author: &str, at: &Timestamp) -> Result<Comment, Box<dyn Error>> {
    Ok(Comment::new(
        ExternalId::parse(id)?,
        ActorId::parse(author)?,
        at.clone(),
        at.clone(),
    )?)
}

pub(crate) fn review(
    id: &str,
    author: &str,
    decision: ReviewDecision,
    at: Option<Timestamp>,
) -> Result<Review, Box<dyn Error>> {
    Ok(Review::new(
        ExternalId::parse(id)?,
        ActorId::parse(author)?,
        decision,
        at,
    )?)
}

pub(crate) fn make_pr(
    repo: &str,
    number: u64,
    at: &Timestamp,
    conclusion: Option<CiConclusion>,
) -> Result<PullRequest, Box<dyn Error>> {
    let mut builder = PrBuilder::open(number, 'a', at.clone())
        .repository(repo)
        .title(&format!("PR {number}"))
        .author("octocat");
    if let Some(conclusion) = conclusion {
        builder = builder.ci(ci_run(
            &format!("check-{number}"),
            "ci",
            1,
            CiStatus::Completed,
            Some(conclusion),
            Some(at.clone()),
        )?);
    }
    builder.build()
}
