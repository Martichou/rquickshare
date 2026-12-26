use std::sync::Arc;
use std::time::Duration;

use bluer::adv::Advertisement;
use bluer::UuidExt;
use bytes::Bytes;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::utils::gen_random;

/// Fast Initiation, version 1: the model, the metadata, the power and no
/// ultra-wideband address.
const SERVICE_DATA: [u8; 14] = [252, 18, 142, 1, 66, 0, 0, 0, 0, 0, 0, 0, 0, 0];
/// Then a salt and the hash of a secret: random, as there is no secret.
const RANDOM_BYTES: usize = 9;
/// Last, what the receivers are asked for: to show up over Bluetooth too, as
/// they may not be on the same network.
const FLAGS: u8 = 0x80;

/// Devices show their name for a while after an advertisement that is new to
/// them, then hide it again, even if the same one goes on.
const RENEW_AFTER: Duration = Duration::from_secs(15);

const INNER_NAME: &str = "BleAdvertiser";

#[derive(Debug, Clone)]
pub struct BleAdvertiser {
    adapter: Arc<bluer::Adapter>,
}

impl BleAdvertiser {
    pub async fn new() -> Result<Self, anyhow::Error> {
        let session = bluer::Session::new().await?;
        let adapter = session.default_adapter().await?;
        adapter.set_powered(true).await?;

        Ok(Self {
            adapter: Arc::new(adapter),
        })
    }

    /// As `new`, but leaves Bluetooth as it is: an error if it is off.
    pub async fn if_powered() -> Result<Self, anyhow::Error> {
        let session = bluer::Session::new().await?;
        let adapter = session.default_adapter().await?;
        if !adapter.is_powered().await? {
            return Err(anyhow::anyhow!("Bluetooth is off"));
        }

        Ok(Self {
            adapter: Arc::new(adapter),
        })
    }

    pub async fn run(&self, ctk: CancellationToken) -> Result<(), anyhow::Error> {
        info!(
            "{INNER_NAME}: advertising on Bluetooth adapter {} with address {}",
            self.adapter.name(),
            self.adapter.address().await?
        );

        let service_uuid = Uuid::from_u16(0xFE2C);
        loop {
            let mut data = SERVICE_DATA.to_vec();
            data.extend(gen_random(RANDOM_BYTES));
            data.push(FLAGS);
            let handle = self
                .adapter
                .advertise(self.get_advertisment(service_uuid, data.into()))
                .await?;
            tokio::select! {
                _ = ctk.cancelled() => {
                    info!("{INNER_NAME}: tracker cancelled, returning");
                    return Ok(());
                }
                _ = tokio::time::sleep(RENEW_AFTER) => {}
            }
            drop(handle);
        }
    }

    fn get_advertisment(&self, service_uuid: Uuid, adv_data: Bytes) -> Advertisement {
        Advertisement {
            advertisement_type: bluer::adv::Type::Broadcast,
            service_data: [(service_uuid, adv_data.into())].into(),
            ..Default::default()
        }
    }
}
