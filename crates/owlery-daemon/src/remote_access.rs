// SPDX-License-Identifier: GPL-3.0-or-later

//! Credential-aware transport access for daemon-owned background work.

use owlery_transport::{Destination, Ftp, SystemSsh, Target, Transport};
use std::path::PathBuf;

#[derive(Clone)]
pub struct Access {
    pub ssh_config: Option<PathBuf>,
    pub secrets: crate::secrets::Secrets,
    pub emitter: Option<zbus::object_server::SignalEmitter<'static>>,
}

impl Access {
    pub async fn open(&self, host: &str) -> Result<Box<dyn Transport>, String> {
        let target = Target {
            host: host.to_owned(),
            config_file: self.ssh_config.clone(),
        };
        let opened = match target.destination().map_err(|e| e.to_string())? {
            Destination::Ssh(target) => SystemSsh::connect(target)
                .await
                .map(|t| Box::new(t) as Box<dyn Transport>),
            Destination::Ftp(address) => {
                let password = self
                    .password(&address.render(), &address.prompt())
                    .await
                    .ok_or_else(|| "nobody answered the password prompt".to_owned())?;
                Ftp::connect(&address.target(&password))
                    .await
                    .map(|t| Box::new(t) as Box<dyn Transport>)
            }
            owlery_transport::Destination::S3(address) => {
                let password = self
                    .password(&address.render(), &address.prompt())
                    .await
                    .ok_or_else(|| "nobody answered the credential prompt".to_owned())?;
                owlery_transport::S3::connect(&address, &password)
                    .await
                    .map(|t| Box::new(t) as Box<dyn Transport>)
            }
            owlery_transport::Destination::WebDav(address) => {
                let password = self
                    .password(&address.render(), &address.prompt())
                    .await
                    .ok_or_else(|| "nobody answered the credential prompt".to_owned())?;
                if address.endpoint.starts_with("http:") {
                    owlery_transport::WebDav::connect_plaintext(
                        &address,
                        &password,
                        owlery_transport::PlaintextWarning::for_host(&address.endpoint),
                    )
                    .await
                    .map(|t| Box::new(t) as Box<dyn Transport>)
                } else {
                    owlery_transport::WebDav::connect(&address, &password)
                        .await
                        .map(|t| Box::new(t) as Box<dyn Transport>)
                }
            }
        };
        opened.map_err(|e| owlery_transport::describe(&e))
    }

    async fn password(&self, tag: &str, prompt: &str) -> Option<String> {
        use crate::secrets::Ask;
        match self.secrets.ask(tag, prompt).await {
            Ask::Cached(secret) => Some(secret),
            Ask::Joined { id, waiter } => self.secrets.wait(id, waiter).await,
            Ask::Ask { id, waiter } => {
                self.show(id, tag, prompt).await?;
                self.secrets.wait(id, waiter).await
            }
            Ask::Unlock { question, waiter } => {
                self.show(question.id, &question.tag, &question.prompt)
                    .await?;
                self.secrets.wait(question.id, waiter).await
            }
        }
    }

    async fn show(&self, id: u64, tag: &str, prompt: &str) -> Option<()> {
        if let Some(emitter) = &self.emitter {
            if crate::service::SecretService::secret_needed(emitter, id, tag, prompt)
                .await
                .is_ok()
            {
                return Some(());
            }
        }
        self.secrets.cancel(id).await;
        None
    }
}
