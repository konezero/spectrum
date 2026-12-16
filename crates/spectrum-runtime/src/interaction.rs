//! Explicitly bounded interaction groups; completion is caller-declared.
use spectrum_contracts::{FrameId, Generation, Receipt, SurfaceId};
use std::collections::{HashMap, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteractionFrame {
    pub surface: SurfaceId,
    pub generation: Generation,
    pub frame: FrameId,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InteractionResult {
    pub id: u64,
    pub cancelled: bool,
    pub elapsed_ms: u64,
    pub start_frame: Option<InteractionFrame>,
    pub end_frame: Option<InteractionFrame>,
    pub receipts: Vec<Receipt>,
}

struct Active {
    started_ms: u64,
    start_frame: Option<InteractionFrame>,
    receipts: Vec<Receipt>,
}

#[derive(Default)]
pub struct Interactions {
    active: HashMap<u64, Active>,
    finished: VecDeque<InteractionResult>,
}

impl Interactions {
    pub fn start(
        &mut self,
        id: u64,
        now_ms: u64,
        frame: Option<InteractionFrame>,
    ) -> Result<(), &'static str> {
        if self.active.len() >= 16 {
            return Err("too many active interactions");
        }
        if self.active.contains_key(&id) || self.finished.iter().any(|i| i.id == id) {
            return Err("interaction id collision");
        }
        self.active.insert(
            id,
            Active {
                started_ms: now_ms,
                start_frame: frame,
                receipts: Vec::new(),
            },
        );
        Ok(())
    }
    pub fn validate(&self, id: u64) -> Result<(), &'static str> {
        let active = self
            .active
            .get(&id)
            .ok_or("unknown or completed interaction")?;
        if active.receipts.len() >= 64 {
            return Err("interaction receipt limit reached; finish it first");
        }
        Ok(())
    }
    pub fn record(&mut self, id: u64, receipt: Receipt) -> Result<(), &'static str> {
        self.validate(id)?;
        self.active
            .get_mut(&id)
            .expect("validated")
            .receipts
            .push(receipt);
        Ok(())
    }
    pub fn finish(
        &mut self,
        id: u64,
        cancelled: bool,
        now_ms: u64,
        end_frame: Option<InteractionFrame>,
    ) -> Option<InteractionResult> {
        if let Some(result) = self.finished.iter().find(|i| i.id == id) {
            return Some(result.clone());
        }
        let active = self.active.remove(&id)?;
        let result = InteractionResult {
            id,
            cancelled,
            elapsed_ms: now_ms.saturating_sub(active.started_ms),
            start_frame: active.start_frame,
            end_frame,
            receipts: active.receipts,
        };
        self.finished.push_back(result.clone());
        if self.finished.len() > 64 {
            self.finished.pop_front();
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_contracts::{ActionId, DeliveryStatus};

    fn receipt() -> Receipt {
        Receipt {
            action: ActionId(7),
            kind: "type",
            target: None,
            to: None,
            text_len: Some(4),
            surface: SurfaceId(1),
            generation: Generation(1),
            delivery: DeliveryStatus::Sent,
            frame_before: None,
            frame_after: None,
            sent: None,
        }
    }
    #[test]
    fn explicit_end_retains_bounded_receipts_and_is_idempotent() {
        let mut interactions = Interactions::default();
        interactions.start(1, 100, None).unwrap();
        for _ in 0..64 {
            interactions.record(1, receipt()).unwrap();
        }
        assert!(interactions.record(1, receipt()).is_err());
        let done = interactions.finish(1, false, 900, None).unwrap();
        assert_eq!(done.receipts.len(), 64);
        assert_eq!(done.elapsed_ms, 800);
        assert_eq!(interactions.finish(1, true, 1000, None), Some(done));
        assert!(interactions.record(1, receipt()).is_err());
        interactions.start(2, 1000, None).unwrap();
        assert!(interactions.finish(2, true, 1001, None).unwrap().cancelled);
    }
}
