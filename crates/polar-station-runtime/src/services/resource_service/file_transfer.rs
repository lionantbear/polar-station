//! In-flight file operations only. A receiver closes at the publication boundary.
//! Durable upload status and history stay in the existing SQLite stores.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

#[derive(Default, Clone)]
pub(super) struct Transfers(Arc<Mutex<HashMap<String, Option<oneshot::Sender<()>>>>>);

pub(super) struct Transfer {
    registry: Transfers,
    id: String,
    pub cancel: oneshot::Receiver<()>,
}

impl Transfers {
    pub fn begin(&self, id: String) -> Result<Transfer, &'static str> {
        let mut active = self.0.lock().expect("transfer registry");
        let (sender, cancel) = oneshot::channel();
        let std::collections::hash_map::Entry::Vacant(slot) = active.entry(id.clone()) else {
            return Err("This transfer is already running.");
        };
        slot.insert(Some(sender));
        Ok(Transfer {
            registry: self.clone(),
            id,
            cancel,
        })
    }

    pub fn cancel(&self, id: &str) -> Result<(), String> {
        let sender = self
            .0
            .lock()
            .expect("transfer registry")
            .get_mut(id)
            .and_then(Option::take);
        if sender.is_some_and(|s| s.send(()).is_ok()) {
            Ok(())
        } else {
            Err("This transfer has finished or is being published. Check history.".into())
        }
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        self.registry
            .0
            .lock()
            .expect("transfer registry")
            .remove(&self.id);
    }
}


