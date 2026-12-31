//! RNDIS control state machine over EP0 of the claimed comm interface (PLAN.md O-R3):
//! INITIALIZE → QUERY 802_3_PERMANENT_ADDRESS → SET PACKET_FILTER, plus servicing device-initiated KEEPALIVE and
//! INDICATE_STATUS. Transport-agnostic (`ControlChannel`) so it is tested against a scripted fake device.

use std::future::Future;
use std::io;
use std::time::Duration;

use super::rndis::{self, ControlMsg};
use super::wire::Mac;

pub trait ControlChannel: Send {
    /// SEND_ENCAPSULATED_COMMAND.
    fn send(&mut self, msg: &[u8]) -> impl Future<Output = io::Result<()>> + Send;
    /// GET_ENCAPSULATED_RESPONSE; an empty Vec means nothing pending.
    fn recv(&mut self) -> impl Future<Output = io::Result<Vec<u8>>> + Send;
}

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("usb: {0}")]
    Io(#[from] io::Error),
    #[error("no completion for request {0}")]
    Timeout(u32),
    #[error("device status {status:#010x} for request {request}")]
    Status { request: u32, status: u32 },
    #[error("bad reply: {0}")]
    Bad(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceInfo {
    pub max_transfer: u32,
    pub max_packets_per_transfer: u32,
    pub alignment: u32,
    pub device_mac: Mac,
}

/// What we advertise as our receive transfer size (TetherKitNext's default; the V2437 answered 15800).
pub const HOST_MAX_TRANSFER: u32 = 16384;
const POLLS: u32 = 50;
const POLL_GAP: Duration = Duration::from_millis(20);

pub struct Control<C: ControlChannel> {
    chan: C,
    next_id: u32,
    pub indications: Vec<u32>,
}

impl<C: ControlChannel> Control<C> {
    pub fn new(chan: C) -> Self {
        Self { chan, next_id: 0, indications: Vec::new() }
    }

    /// Only the last few are kept: a phone may send them without end.
    fn indicate(&mut self, status: u32) {
        if self.indications.len() >= 16 {
            self.indications.remove(0);
        }
        self.indications.push(status);
    }

    fn id(&mut self) -> u32 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    /// Send one request and wait for its completion, answering keepalives and recording indications meanwhile.
    async fn exchange(&mut self, msg: &[u8], request: u32) -> Result<ControlMsg, ControlError> {
        self.chan.send(msg).await?;
        for _ in 0..POLLS {
            let r = self.chan.recv().await?;
            if r.is_empty() {
                tokio::time::sleep(POLL_GAP).await;
                continue;
            }
            match rndis::parse_control(&r).map_err(|e| ControlError::Bad(e.to_string()))? {
                ControlMsg::KeepAlive { request_id } => {
                    self.chan.send(&rndis::encode_keepalive_cmplt(request_id)).await?;
                }
                ControlMsg::IndicateStatus { status } => self.indicate(status),
                m => {
                    let (id, status) = match &m {
                        ControlMsg::InitializeCmplt { request_id, status, .. }
                        | ControlMsg::QueryCmplt { request_id, status, .. }
                        | ControlMsg::SetCmplt { request_id, status }
                        | ControlMsg::KeepAliveCmplt { request_id, status } => (*request_id, *status),
                        _ => continue,
                    };
                    if id != request {
                        continue; // stale completion
                    }
                    if status != rndis::STATUS_SUCCESS {
                        return Err(ControlError::Status { request, status });
                    }
                    return Ok(m);
                }
            }
        }
        Err(ControlError::Timeout(request))
    }

    pub async fn initialize(&mut self) -> Result<DeviceInfo, ControlError> {
        let id = self.id();
        let (max_transfer, max_packets_per_transfer, alignment) =
            match self.exchange(&rndis::encode_initialize(id, HOST_MAX_TRANSFER), id).await? {
                ControlMsg::InitializeCmplt { max_transfer, max_packets_per_transfer, alignment, .. } => {
                    (max_transfer, max_packets_per_transfer.max(1), alignment)
                }
                m => return Err(ControlError::Bad(format!("{m:?}"))),
            };
        let id = self.id();
        let device_mac = match self.exchange(&rndis::encode_query(id, rndis::OID_802_3_PERMANENT_ADDRESS), id).await? {
            ControlMsg::QueryCmplt { info, .. } if info.len() >= 6 => {
                let mut m = [0u8; 6];
                m.copy_from_slice(&info[..6]);
                m
            }
            m => return Err(ControlError::Bad(format!("mac query: {m:?}"))),
        };
        let id = self.id();
        let filter = rndis::PACKET_FILTER_DEFAULT.to_le_bytes();
        self.exchange(&rndis::encode_set(id, rndis::OID_GEN_CURRENT_PACKET_FILTER, &filter), id).await?;
        Ok(DeviceInfo { max_transfer, max_packets_per_transfer, alignment, device_mac })
    }

    /// Called when the interrupt endpoint signals RESPONSE_AVAILABLE: drain and service.
    pub async fn service(&mut self) -> Result<(), ControlError> {
        for _ in 0..8 {
            let r = self.chan.recv().await?;
            if r.is_empty() {
                return Ok(());
            }
            match rndis::parse_control(&r) {
                Ok(ControlMsg::KeepAlive { request_id }) => {
                    self.chan.send(&rndis::encode_keepalive_cmplt(request_id)).await?
                }
                Ok(ControlMsg::IndicateStatus { status }) => self.indicate(status),
                Ok(_) => {}
                Err(e) => tracing::debug!("ignoring bad control message: {e}"),
            }
        }
        Ok(())
    }
}
