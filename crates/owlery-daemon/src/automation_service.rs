// SPDX-License-Identifier: GPL-3.0-or-later

//! The bus surface for persisted sync schedules and folder watches.

use crate::automation::{Automation, Spec};
use zbus::{fdo, interface};

pub struct AutomationService {
    automation: Automation,
}

impl AutomationService {
    pub fn new(automation: Automation) -> Self {
        Self { automation }
    }
}

#[interface(name = "io.owlery.Automation1")]
impl AutomationService {
    async fn add(&self, spec: &str) -> fdo::Result<u64> {
        let spec: Spec = serde_json::from_str(spec)
            .map_err(|e| fdo::Error::InvalidArgs(format!("invalid automation: {e}")))?;
        self.automation.add(spec).await.map_err(fdo::Error::Failed)
    }

    async fn list(&self) -> fdo::Result<String> {
        serde_json::to_string(&self.automation.list().await)
            .map_err(|e| fdo::Error::Failed(e.to_string()))
    }

    async fn set_enabled(&self, id: u64, enabled: bool) -> fdo::Result<()> {
        self.automation
            .set_enabled(id, enabled)
            .await
            .map_err(fdo::Error::Failed)
    }

    async fn run_now(&self, id: u64) -> fdo::Result<()> {
        self.automation
            .run_now(id)
            .await
            .map_err(fdo::Error::Failed)
    }

    async fn remove(&self, id: u64) -> fdo::Result<()> {
        self.automation.remove(id).await.map_err(fdo::Error::Failed)
    }
}
