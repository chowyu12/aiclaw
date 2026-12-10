use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use prost::Message;
use serde_json::json;

use crate::channels::socket::FRAME_LIMIT;

// Feishu's pbbp2 Frame and Header use the same field numbers as the v3 SDK.
#[derive(Clone, PartialEq, Message)]
pub(super) struct Frame {
    #[prost(uint64, required, tag = "1")]
    pub seq_id: u64,
    #[prost(uint64, required, tag = "2")]
    pub log_id: u64,
    #[prost(int32, required, tag = "3")]
    pub service: i32,
    #[prost(int32, required, tag = "4")]
    pub method: i32,
    #[prost(message, repeated, tag = "5")]
    pub headers: Vec<Header>,
    #[prost(string, optional, tag = "6")]
    pub payload_encoding: Option<String>,
    #[prost(string, optional, tag = "7")]
    pub payload_type: Option<String>,
    #[prost(bytes = "vec", optional, tag = "8")]
    pub payload: Option<Vec<u8>>,
    #[prost(string, optional, tag = "9")]
    pub log_id_new: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub(super) struct Header {
    #[prost(string, required, tag = "1")]
    pub key: String,
    #[prost(string, required, tag = "2")]
    pub value: String,
}

impl Frame {
    pub(super) fn header(&self, key: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|item| item.key == key)
            .map(|item| item.value.as_str())
    }

    pub(super) fn ping(service: i32) -> Self {
        Self {
            service,
            headers: vec![Header {
                key: "type".into(),
                value: "ping".into(),
            }],
            ..Self::default()
        }
    }

    pub(super) fn ack(mut self, code: u16, started: Instant) -> Self {
        self.headers.retain(|header| header.key != "biz_rt");
        self.headers.push(Header {
            key: "biz_rt".into(),
            value: started.elapsed().as_millis().to_string(),
        });
        self.payload = Some(
            json!({"code":code,"headers":null,"data":null})
                .to_string()
                .into_bytes(),
        );
        self
    }
}

struct Partial {
    chunks: Vec<Option<Vec<u8>>>,
    size: usize,
    expires: Instant,
}

#[derive(Default)]
pub(super) struct Fragments(HashMap<String, Partial>);

impl Fragments {
    pub(super) fn assemble(&mut self, frame: &mut Frame) -> Result<Option<Vec<u8>>, ()> {
        let Some(total) = frame.header("sum") else {
            return Ok(Some(frame.payload.take().unwrap_or_default()));
        };
        let total = total.parse::<usize>().map_err(|_| ())?;
        if total <= 1 {
            return Ok(Some(frame.payload.take().unwrap_or_default()));
        }
        if total > 32 {
            return Err(());
        }
        let message = frame
            .header("message_id")
            .filter(|id| !id.is_empty() && id.len() <= 512)
            .ok_or(())?
            .to_owned();
        let index = frame
            .header("seq")
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|index| *index < total)
            .ok_or(())?;
        let now = Instant::now();
        self.0.retain(|_, partial| partial.expires > now);
        if self.0.len() >= 16 && !self.0.contains_key(&message) {
            return Err(());
        }
        let partial = self.0.entry(message.clone()).or_insert_with(|| Partial {
            chunks: vec![None; total],
            size: 0,
            expires: now + Duration::from_secs(5),
        });
        if partial.chunks.len() != total {
            self.0.remove(&message);
            return Err(());
        }
        let payload = frame.payload.take().unwrap_or_default();
        if let Some(prior) = &partial.chunks[index] {
            if prior != &payload {
                self.0.remove(&message);
                return Err(());
            }
        } else {
            partial.size += payload.len();
            if partial.size > FRAME_LIMIT {
                self.0.remove(&message);
                return Err(());
            }
            partial.chunks[index] = Some(payload);
        }
        if partial.chunks.iter().any(Option::is_none) {
            return Ok(None);
        }
        let partial = self.0.remove(&message).ok_or(())?;
        Ok(Some(
            partial.chunks.into_iter().flatten().flatten().collect(),
        ))
    }
}
