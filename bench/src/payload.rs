//! Deterministic payloads shared by the sender and offline trace reader.
//! Parse templates once. Counting validated bytes never renders the body.
use super::check;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
use std::io::{self, Write};

#[derive(Debug, Clone, Copy)]
pub struct Variables {
    pub lane: u64,
    pub sequence: u64,
    pub index: u64,
}

impl Variables {
    pub fn arrival(index: u64, lanes: usize) -> Self {
        Self {
            lane: index % lanes as u64,
            sequence: index / lanes as u64,
            index,
        }
    }
    pub fn warm(lane: usize) -> Self {
        Self {
            lane: lane as u64,
            sequence: u64::MAX,
            index: u64::MAX - lane as u64,
        }
    }
    fn values(self) -> [u64; 3] {
        [self.lane, self.sequence, self.index]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Body {
    Text(String),
    Encoded {
        #[serde(serialize_with = "encode", deserialize_with = "decode")]
        base64: Vec<u8>,
    },
    Dynamic {
        template: Template,
    },
}

impl From<&str> for Body {
    fn from(s: &str) -> Self {
        Self::Text(s.to_owned())
    }
}

fn encode<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&STANDARD.encode(bytes))
}
fn decode<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    STANDARD
        .decode(String::deserialize(d)?)
        .map_err(D::Error::custom)
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Template {
    source: String,
    // Each entry identifies a placeholder and its byte offsets in source.
    fields: Vec<(usize, usize, usize)>,
    literal_bytes: usize,
    counts: [usize; 3],
}

impl Serialize for Template {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.source)
    }
}

impl TryFrom<String> for Template {
    type Error = io::Error;
    fn try_from(source: String) -> io::Result<Self> {
        let mut fields = Vec::new();
        let mut counts = [0; 3];
        let mut literal_bytes = source.len();
        let mut cursor = 0;
        while let Some(start) = source[cursor..].find("${") {
            let start = cursor + start;
            let suffix = &source[start + 2..];
            let (name, _) = suffix
                .split_once('}')
                .ok_or_else(|| io::Error::other("unfinished placeholder"))?;
            let key = match name {
                "lane" => 0,
                "sequence" => 1,
                "index" => 2,
                _ => return Err(io::Error::other("unknown placeholder")),
            };
            check(fields.len() < 64, "too many placeholders")?;
            cursor = start + name.len() + 3;
            fields.push((start, cursor, key));
            counts[key] += 1;
            literal_bytes -= cursor - start;
        }
        Ok(Self {
            source,
            fields,
            counts,
            literal_bytes,
        })
    }
}

impl Body {
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Text(s) => Some(s.as_bytes()),
            Self::Encoded { base64 } => Some(base64),
            Self::Dynamic { .. } => None,
        }
    }
    pub fn bound(&self) -> usize {
        match self {
            Self::Dynamic { template: t } => t.literal_bytes + 20 * t.fields.len(),
            _ => self.bytes().unwrap().len(),
        }
    }
    pub fn len_at(&self, vars: Variables) -> usize {
        match self {
            Self::Dynamic { template: t } => {
                t.literal_bytes
                    + vars
                        .values()
                        .into_iter()
                        .zip(t.counts)
                        .map(|(v, n)| n * (v.max(1).ilog10() as usize + 1))
                        .sum::<usize>()
            }
            _ => self.bytes().unwrap().len(),
        }
    }
    pub fn append(&self, out: &mut Vec<u8>, vars: Variables) {
        if let Self::Dynamic { template: t } = self {
            let values = vars.values();
            let mut previous = 0;
            for &(start, end, key) in &t.fields {
                out.extend_from_slice(&t.source.as_bytes()[previous..start]);
                write!(out, "{}", values[key]).expect("Vec writer");
                previous = end;
            }
            out.extend_from_slice(&t.source.as_bytes()[previous..]);
        } else {
            out.extend_from_slice(self.bytes().unwrap());
        }
    }
}
