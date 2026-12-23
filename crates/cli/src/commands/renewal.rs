//! New tokens for a publish that outlasts its first one (docs/api.md 6.5): `commit` takes any
//! token of the same project that covers the version, so nothing is uploaded twice.

use std::time::Duration;

use anyhow::bail;
use sreg_core::login::LoginPurpose;
use sreg_core::retry::{is_retryable, RetryPolicy};
use sreg_core::Error;

use crate::cli::GlobalArgs;
use crate::{context, login};

/// How often a login asks again before it gives up. A login session ends after 10 minutes, so
/// this is about 12 hours; the registry takes the commit of an image for 23.
const LOGIN_SESSIONS: u32 = 72;

/// Pause of a login after a network failure.
const LOGIN_PAUSE: Duration = Duration::from_secs(5);

/// Asks for the approval of `purpose` again, as `project`, and returns the new token.
///
/// Nobody may be at the terminal by now, and giving up would lose the upload, so a session
/// that ends without an answer is followed by another one. A refusal is final.
pub async fn login_token(
    global: &GlobalArgs,
    purpose: &LoginPurpose,
    project: &str,
) -> anyhow::Result<String> {
    eprintln!(
        "The token of the login has expired before everything was published. What is uploaded is \
         kept; approve the same request again as {project} to finish."
    );
    let mut global = global.clone();
    let mut sessions = 1;
    loop {
        let err = match login::acquire(&global, purpose).await {
            Ok(issued) if issued.project == project => return Ok(issued.token),
            Ok(issued) => bail!(
                "it was approved as {}, but the upload belongs to {project}",
                issued.project
            ),
            Err(err) => err,
        };
        let ended = match err.downcast_ref::<Error>() {
            Some(Error::Api { status: 404, .. }) => true,
            Some(cause) if is_retryable(cause) => false,
            _ => return Err(err),
        };
        if sessions >= LOGIN_SESSIONS {
            return Err(err);
        }
        sessions += 1;
        if ended {
            eprintln!("Nobody has answered the request; asking again.");
        } else {
            eprintln!("The login failed ({err:#}); asking again.");
            tokio::time::sleep(LOGIN_PAUSE).await;
        }
        // One page in the browser is enough; the next links are only printed.
        global.no_browser = true;
    }
}

/// Requests another GitHub Actions OIDC token, more than once if need be, because a failure
/// loses the upload.
pub async fn oidc_token(global: &GlobalArgs, project: Option<&str>) -> anyhow::Result<String> {
    eprintln!("The OIDC token has expired before everything was published; requesting a new one.");
    let registry = context::registry(global)?;
    let retry = RetryPolicy::default();
    let mut attempt = 1;
    loop {
        match context::token(global, &registry, true, project).await {
            Err(_) if attempt < retry.attempts => {
                retry.wait(attempt).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}
