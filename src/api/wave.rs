use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde::Serialize;
use time::{OffsetDateTime, macros::format_description};

pub const FROM: &str = "tuiya-my-wave";

pub fn timestamp() -> String {
    OffsetDateTime::now_utc()
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .expect("UTC timestamp")
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaveSession {
    pub session_id: String,
    pub seeds: Vec<String>,
}

/// Shared by the tracks in one response, not by the whole playback queue.
#[derive(Debug)]
pub struct WaveOrigin {
    pub session: Arc<WaveSession>,
    pub batch_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Event {
    RadioStarted {
        from: &'static str,
    },
    TrackStarted {
        track_id: String,
    },
    TrackFinished {
        track_id: String,
        total_played_seconds: f64,
        #[serde(skip_serializing_if = "Option::is_none")]
        track_length_seconds: Option<f64>,
    },
    Skip {
        track_id: String,
        total_played_seconds: f64,
    },
}

#[derive(Clone, Debug, Serialize)]
struct TimedEvent {
    timestamp: String,
    #[serde(flatten)]
    kind: Event,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Feedback {
    event: TimedEvent,
    #[serde(skip_serializing_if = "Option::is_none")]
    batch_id: Option<String>,
    from: &'static str,
}

#[derive(Serialize)]
pub struct SessionFeedbacks {
    #[serde(flatten)]
    session: WaveSession,
    feedbacks: Vec<Feedback>,
}

/// Web's batched protocol: new/tracks/standalone flush all consume the same
/// ordered stream. A failed or cancelled request leaves its snapshot intact.
#[derive(Default)]
pub struct FeedbackQueue {
    pending: Mutex<Vec<(Arc<WaveSession>, Feedback)>>,
    sending: tokio::sync::Mutex<()>,
}

impl FeedbackQueue {
    pub fn push(&self, origin: &WaveOrigin, kind: Event) {
        let batch_id = match kind {
            Event::RadioStarted { .. } => None,
            _ => origin.batch_id.clone(),
        };
        self.pending.lock().unwrap().push((
            Arc::clone(&origin.session),
            Feedback {
                event: TimedEvent {
                    timestamp: timestamp(),
                    kind,
                },
                batch_id,
                from: FROM,
            },
        ));
    }

    pub fn is_empty(&self) -> bool {
        self.pending.lock().unwrap().is_empty()
    }

    pub async fn send<T>(
        &self,
        request: impl AsyncFnOnce(&[SessionFeedbacks]) -> Result<T>,
    ) -> Result<T> {
        let _guard = self.sending.lock().await;
        let (count, groups) = {
            let pending = self.pending.lock().unwrap();
            let mut groups: Vec<SessionFeedbacks> = Vec::new();
            for (session, feedback) in pending.iter() {
                if let Some(group) = groups
                    .iter_mut()
                    .find(|g| g.session.session_id == session.session_id)
                {
                    group.feedbacks.push(feedback.clone());
                } else {
                    groups.push(SessionFeedbacks {
                        session: session.as_ref().clone(),
                        feedbacks: vec![feedback.clone()],
                    });
                }
            }
            (pending.len(), groups)
        };
        let result = request(&groups).await?;
        self.pending.lock().unwrap().drain(..count);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn acknowledge_only_the_sent_prefix_even_across_session_changes() {
        let origin = |id: &str| WaveOrigin {
            session: Arc::new(WaveSession {
                session_id: id.into(),
                seeds: vec![id.into()],
            }),
            batch_id: Some("batch".into()),
        };
        let q = FeedbackQueue::default();
        let radio = || Event::RadioStarted { from: FROM };
        q.push(&origin("old"), radio());
        q.push(&origin("new"), radio());
        q.send(async |groups| {
            let body = serde_json::to_value(groups)?;
            assert_eq!(body[0]["sessionId"], "old");
            assert_eq!(body[1]["seeds"][0], "new");
            let start = &body[0]["feedbacks"][0];
            assert!(start.get("batchId").is_none());
            assert_eq!(start["from"], start["event"]["from"]);
            q.push(
                &origin("new"),
                Event::TrackStarted {
                    track_id: "3:4".into(),
                },
            );
            Ok(())
        })
        .await
        .unwrap();
        q.send(async |groups| {
            let body = serde_json::to_value(groups)?;
            assert_eq!(groups.len(), 1);
            assert_eq!(body[0]["sessionId"], "new");
            assert_eq!(body[0]["feedbacks"].as_array().unwrap().len(), 1);
            assert_eq!(body[0]["feedbacks"][0]["event"]["type"], "trackStarted");
            Ok(())
        })
        .await
        .unwrap();
        assert!(q.is_empty());
    }
}
