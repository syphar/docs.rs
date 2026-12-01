use crate::cache::{SURROGATE_KEY_ALL_CRATE_WARNINGS, crate_warnings_surrogate_key};
use docs_rs_context::Context;
use docs_rs_fastly::{Cdn, CdnBehaviour as _};
use docs_rs_headers::SurrogateKey;
use docs_rs_types::KrateName;
use std::{collections::HashSet, sync::Arc};
use tokio::sync::broadcast::{Receiver, error::RecvError};
use tracing::{error, warn};

/// Purge cached crate warnings whenever their rustsec or std-replacement data changes.
///
/// Runs in every web process: each one purges after its own data swap, so the CDN
/// can't refill from a process that still has the old data.
pub(crate) fn spawn_crate_warnings_purgers(context: &Context) {
    let Some(cdn) = context.cdn() else {
        return;
    };

    if let Some(rustsec) = context.rustsec() {
        tokio::spawn(purge_crate_warnings(
            "rustsec",
            rustsec.subscribe(),
            cdn.clone(),
        ));
    }
    if let Some(replacements) = context.std_replacements() {
        tokio::spawn(purge_crate_warnings(
            "std-replacements",
            replacements.subscribe(),
            cdn.clone(),
        ));
    }

    // Purge everything *after* subscribing: the CDN might hold warnings from a previous
    // process, and data swapped before we subscribed is only covered by this purge.
    tokio::spawn({
        let cdn = cdn.clone();
        async move { purge(&cdn, "startup", vec![SURROGATE_KEY_ALL_CRATE_WARNINGS]).await }
    });
}

async fn purge(cdn: &Cdn, source: &'static str, keys: Vec<SurrogateKey>) {
    if let Err(err) = cdn.purge_surrogate_keys(keys).await {
        error!(?err, source, "failed to purge crate warnings");
    }
}

async fn purge_crate_warnings(
    source: &'static str,
    mut changes: Receiver<Arc<HashSet<KrateName>>>,
    cdn: Arc<Cdn>,
) {
    loop {
        let keys = match changes.recv().await {
            Ok(crates) => crates.iter().map(crate_warnings_surrogate_key).collect(),
            Err(RecvError::Lagged(missed)) => {
                warn!(missed, source, "missed crate-warning changes, purging all");
                vec![SURROGATE_KEY_ALL_CRATE_WARNINGS]
            }
            Err(RecvError::Closed) => break,
        };

        purge(&cdn, source, keys).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use docs_rs_headers::SurrogateKeys;
    use docs_rs_types::testing::{BAR, FOO};
    use tokio::sync::broadcast;

    async fn purged_after(
        send: impl FnOnce(&broadcast::Sender<Arc<HashSet<KrateName>>>),
    ) -> Result<SurrogateKeys> {
        let cdn = Arc::new(Cdn::mock());
        let (sender, receiver) = broadcast::channel(1);
        send(&sender);
        drop(sender);
        // the sender is dropped, so this returns once the buffered changes are processed.
        purge_crate_warnings("test", receiver, cdn.clone()).await;
        cdn.purged_keys().await
    }

    #[tokio::test]
    async fn purges_changed_crates() -> Result<()> {
        let purged = purged_after(|sender| {
            sender.send(Arc::new(HashSet::from([FOO, BAR]))).unwrap();
        })
        .await?;

        assert_eq!(
            purged,
            SurrogateKeys::from_iter_until_full([
                crate_warnings_surrogate_key(&FOO),
                crate_warnings_surrogate_key(&BAR),
            ])
        );
        Ok(())
    }

    #[tokio::test]
    async fn purges_all_crate_warnings_when_lagging() -> Result<()> {
        // capacity is 1, so the first change is overwritten and the receiver lags.
        let purged = purged_after(|sender| {
            sender.send(Arc::new(HashSet::from([FOO]))).unwrap();
            sender.send(Arc::new(HashSet::from([BAR]))).unwrap();
        })
        .await?;

        assert_eq!(
            purged,
            SurrogateKeys::from_iter_until_full([
                SURROGATE_KEY_ALL_CRATE_WARNINGS,
                crate_warnings_surrogate_key(&BAR),
            ])
        );
        Ok(())
    }
}
