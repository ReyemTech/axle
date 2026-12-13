//! The CI failure episodes behind the process metrics' flakes (`RollupDomain::CiEpisodes`).
//!
//! The raw flakes query (`queries.rs`) walks every CI observation of each PR head seen in
//! the window, in order, with `LAG` and `LEAD`: a **failure episode** starts at a failing
//! observation whose head's previous failing or passing observation was not failing, and
//! **recovers** at the head's next such transition (a passing observation). Pending and
//! `none` observations are skipped. A window counts the episodes that started in it, or
//! started before it and recovered in it, and the episodes that recovered in it.
//!
//! `ci_episodes` holds those episodes as fact rows, so an every-project read is three index
//! range counts instead of two window passes over the observations:
//!
//! - **Writer:** `observe_ci`, in the transaction that records a failing or passing CI
//!   observation, recomputes that head's episodes from its observations (a handful), so an
//!   observation recorded out of time order lands where the raw query sorts it. On Postgres
//!   it holds the domain's rollup lock shared.
//! - **Rebuild:** recomputes the episodes of every head with a CI observation since a time
//!   (all of them without one) with the raw query's window functions. The leader's
//!   reconcile, `axl stats rebuild --domain ci_episodes` and an archive import run it.
//! - **One project:** read with the raw query. A head's observations can belong to tasks
//!   of several projects (a PR relinked across projects), and a project's timeline is its
//!   own observations only, which per-head facts cannot give.
