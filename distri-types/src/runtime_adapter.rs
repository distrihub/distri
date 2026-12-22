//! Boundary for a host that submits input to a bound agent runtime and reads
//! its execution log. Persist the input identity before attempting delivery.
//! A retry reconciles that identity with the runtime before sending again.

use crate::AgentEventEnvelope;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A generation identifies one runtime binding. A submission id is stable
/// across reconciliation of the same input within that binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    pub session_id: String,
    pub generation: String,
    pub submission_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Queued,
    /// Observed in the intended runtime.
    Accepted,
    /// Delivery may have succeeded. Reconcile before retrying.
    Uncertain,
    Rejected,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeliveryReceipt {
    pub submission: Submission,
    pub state: DeliveryState,
}

impl DeliveryReceipt {
    pub fn confirms(&self, expected: &Submission) -> bool {
        self.state == DeliveryState::Accepted && &self.submission == expected
    }
}

/// A host extension carries a namespaced URI and its own payload. Consumers
/// can skip an unfamiliar URI and still advance their replay position.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum RuntimePayload {
    Execution(AgentEventEnvelope),
    Receipt(DeliveryReceipt),
    Extension { uri: String, value: Value },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeRecord {
    /// Strictly increasing within the session, including across reattachment.
    pub seq: u64,
    pub task_id: String,
    pub payload: RuntimePayload,
}

pub trait RuntimeAdapter {
    type Error;

    fn submit(&self, input: &Submission, text: &str) -> Result<DeliveryReceipt, Self::Error>;
    fn reconcile(&self, input: &Submission) -> Result<DeliveryReceipt, Self::Error>;
    /// Return records strictly after the checkpoint, in ascending order.
    fn read_after(
        &self,
        session_id: &str,
        seq: u64,
        limit: usize,
    ) -> Result<Vec<RuntimeRecord>, Self::Error>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_confirms_only_the_accepted_submission_in_its_binding() {
        let expected = Submission {
            session_id: "s".into(),
            generation: "g".into(),
            submission_id: "m".into(),
        };
        for state in [
            DeliveryState::Queued,
            DeliveryState::Uncertain,
            DeliveryState::Rejected,
            DeliveryState::Accepted,
        ] {
            let receipt = DeliveryReceipt {
                submission: expected.clone(),
                state,
            };
            assert_eq!(
                receipt.confirms(&expected),
                state == DeliveryState::Accepted
            );
            for other in [
                Submission {
                    generation: "previous".into(),
                    ..expected.clone()
                },
                Submission {
                    submission_id: "other".into(),
                    ..expected.clone()
                },
                Submission {
                    session_id: "other".into(),
                    ..expected.clone()
                },
            ] {
                assert!(!receipt.confirms(&other));
            }
        }
    }
}
