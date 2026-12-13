//! The engine's read of a repository's GitHub stacks: one list read per repository pass (not
//! one per PR), with the read credential and the transport's budget. The request and
//! response shapes live in `delivery::github::stacks`.

use super::GithubForge;
use crate::delivery::engine::forge::{ForgeStack, ObserveError, StackList};
use crate::delivery::engine::model::ForgeRepo;
use crate::delivery::github::stacks::{self, RemoteStack};

/// List pages read per pass (`stacks::LIST_PER_PAGE` stacks each), newest first. Stacks
/// come highest number first and open ones are recent, so two pages cover them in practice;
/// past that the list is incomplete and PRs not found keep no answer.
pub const STACK_PAGES: u32 = 2;

impl GithubForge {
    /// `GET /stacks?per_page=100&page=N` for up to `STACK_PAGES` pages. A `404` is a
    /// repository without stacks (`Ok(None)`).
    pub(super) async fn read_stacks(
        &self,
        repo: &ForgeRepo,
    ) -> Result<Option<StackList>, ObserveError> {
        let r = Self::repo_ref(repo)?;
        let mut out = Vec::new();
        let mut page = 1;
        for _ in 0..STACK_PAGES {
            let path = stacks::list_path(&r.owner, &r.name, page);
            let (got, next): (Vec<RemoteStack>, _) = match self.transport.rest_get(&r, &path).await
            {
                Ok(read) => read,
                Err(ObserveError::NotFound) if out.is_empty() => return Ok(None),
                Err(e) => return Err(e),
            };
            out.extend(got.into_iter().map(to_forge_stack));
            match next {
                Some(n) if n > page => page = n,
                _ => {
                    return Ok(Some(StackList {
                        stacks: out,
                        complete: true,
                    }));
                }
            }
        }
        Ok(Some(StackList {
            stacks: out,
            complete: false,
        }))
    }
}

pub fn to_forge_stack(s: RemoteStack) -> ForgeStack {
    ForgeStack {
        number: s.number,
        open: s.open,
        members: s.members(),
    }
}
