//! Borrowed admission for the existing encoded account-file resource policy.

use crate::source::client::{
    MAX_COOKIE_COUNT, MAX_COOKIE_ENTRY_BYTES, MAX_COOKIE_TOTAL_BYTES, validate_cookie_jar,
};
use crate::source::{AuthSession, Result, SourceError, protocol};
use serde::{Serialize, Serializer, ser::SerializeMap};
use std::{collections::BTreeMap, fmt, io};

#[derive(Clone, Copy)]
pub(crate) enum CookieValue<'a> {
    Text(&'a str),
    PercentEncoded(&'a str),
}

impl CookieValue<'_> {
    fn encoded_len(self) -> Result<usize> {
        match self {
            Self::Text(value) => Ok(value.len()),
            Self::PercentEncoded(value) => {
                if value.len() > MAX_COOKIE_ENTRY_BYTES {
                    return Err(SourceError::InvalidResponse("cookie_budget"));
                }
                value.bytes().try_fold(0usize, |bytes, byte| {
                    bytes
                        .checked_add(if component_byte_is_literal(byte) {
                            1
                        } else {
                            3
                        })
                        .ok_or(SourceError::InvalidResponse("cookie_budget"))
                })
            }
        }
    }

    fn into_owned(self) -> String {
        match self {
            Self::Text(value) => value.to_owned(),
            Self::PercentEncoded(value) => protocol::encode_component(value),
        }
    }
}

fn component_byte_is_literal(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
}

struct EncodedComponent<'a>(&'a str);

impl fmt::Display for EncodedComponent<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0.bytes() {
            if component_byte_is_literal(byte) {
                write!(formatter, "{}", char::from(byte))?;
            } else {
                write!(formatter, "%{byte:02X}")?;
            }
        }
        Ok(())
    }
}

impl Serialize for CookieValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Text(value) => serializer.serialize_str(value),
            Self::PercentEncoded(value) => serializer.collect_str(&EncodedComponent(value)),
        }
    }
}

/// Only references to an already admitted jar and selected replacement values.
/// Fixed login overlays and response CAS use the same sorted map semantics.
pub(crate) struct BorrowedCookies<'a> {
    entries: BTreeMap<&'a str, CookieValue<'a>>,
}

impl<'a> BorrowedCookies<'a> {
    pub(crate) fn from_jar(cookies: &'a BTreeMap<String, String>) -> Result<Self> {
        validate_cookie_jar(cookies)?;
        Ok(Self::borrow_valid_jar(cookies))
    }

    fn borrow_valid_jar(cookies: &'a BTreeMap<String, String>) -> Self {
        Self {
            entries: cookies
                .iter()
                .map(|(name, value)| (name.as_str(), CookieValue::Text(value.as_str())))
                .collect(),
        }
    }

    pub(crate) fn set(&mut self, name: &'a str, value: CookieValue<'a>) {
        self.entries.insert(name, value);
    }

    pub(crate) fn remove(&mut self, name: &str) {
        self.entries.remove(name);
    }

    fn validate(&self) -> Result<()> {
        let error = || SourceError::InvalidResponse("cookie_budget");
        if self.entries.len() > MAX_COOKIE_COUNT {
            return Err(error());
        }
        let mut bytes = self
            .entries
            .len()
            .saturating_sub(1)
            .checked_mul(2)
            .ok_or_else(error)?;
        for (name, value) in &self.entries {
            let value_bytes = value.encoded_len()?;
            let entry = name
                .len()
                .checked_add(1)
                .and_then(|bytes| bytes.checked_add(value_bytes))
                .filter(|bytes| *bytes <= MAX_COOKIE_ENTRY_BYTES)
                .ok_or_else(error)?;
            bytes = bytes.checked_add(entry).ok_or_else(error)?;
            if bytes > MAX_COOKIE_TOTAL_BYTES {
                return Err(error());
            }
        }
        Ok(())
    }
}

impl Serialize for BorrowedCookies<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.entries.len()))?;
        for (name, value) in &self.entries {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

/// Field order, names and string encoding match AuthSession's Serialize derive.
/// No selected payload is copied merely to prove this proposal is admissible.
#[derive(Serialize)]
pub(crate) struct AuthSessionView<'a> {
    pub(crate) api_key: &'a str,
    pub(crate) cookies: BorrowedCookies<'a>,
    pub(crate) account_name: &'a str,
    pub(crate) user_vid: &'a str,
    pub(crate) login_time: i64,
    pub(crate) wr_ticket: &'a str,
    pub(crate) wr_wrpa: &'a str,
}

impl<'a> AuthSessionView<'a> {
    pub(crate) fn from_session(session: &'a AuthSession) -> Result<Self> {
        session.validate_cookie_budget()?;
        Ok(Self {
            api_key: &session.api_key,
            cookies: BorrowedCookies::borrow_valid_jar(&session.cookies),
            account_name: &session.account_name,
            user_vid: &session.user_vid,
            login_time: session.login_time,
            wr_ticket: &session.wr_ticket,
            wr_wrpa: &session.wr_wrpa,
        })
    }

    pub(crate) fn login(cookies: BorrowedCookies<'a>, user_vid: &'a str, login_time: i64) -> Self {
        Self {
            api_key: "",
            cookies,
            account_name: "",
            user_vid,
            login_time,
            wr_ticket: "",
            wr_wrpa: "",
        }
    }

    pub(crate) fn admit(self) -> Result<AdmittedAuthSession<'a>> {
        self.cookies.validate()?;
        let mut field_bytes = 0usize;
        for field in [
            self.api_key,
            self.account_name,
            self.user_vid,
            self.wr_ticket,
            self.wr_wrpa,
        ] {
            field_bytes = field_bytes
                .checked_add(field.len())
                .filter(|bytes| *bytes <= AuthSession::MAX_ENCODED_BYTES)
                .ok_or(SourceError::ResponseTooLarge)?;
        }
        let mut counter = EncodedCounter::new(AuthSession::MAX_ENCODED_BYTES);
        if serde_json::to_writer(&mut counter, &self).is_err() {
            return Err(if counter.exceeded {
                SourceError::ResponseTooLarge
            } else {
                SourceError::InvalidResponse("auth_session_encoding")
            });
        }
        Ok(AdmittedAuthSession(self))
    }
}

/// This token can only be constructed after the complete borrowed proposal passes.
pub(crate) struct AdmittedAuthSession<'a>(AuthSessionView<'a>);

impl AdmittedAuthSession<'_> {
    pub(crate) fn into_owned(self) -> AuthSession {
        let view = self.0;
        AuthSession {
            api_key: view.api_key.to_owned(),
            cookies: view
                .cookies
                .entries
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.into_owned()))
                .collect(),
            account_name: view.account_name.to_owned(),
            user_vid: view.user_vid.to_owned(),
            login_time: view.login_time,
            wr_ticket: view.wr_ticket.to_owned(),
            wr_wrpa: view.wr_wrpa.to_owned(),
        }
    }
}

impl AuthSession {
    pub(crate) const MAX_ENCODED_BYTES: usize = 1024 * 1024;

    pub(crate) fn validate_resource_budget(&self) -> Result<()> {
        AuthSessionView::from_session(self)?.admit().map(drop)
    }

    pub(crate) fn encode_validated(&self) -> Result<Vec<u8>> {
        let view = AuthSessionView::from_session(self)?;
        view.cookies.validate()?;
        let mut field_bytes = 0usize;
        for field in [
            view.api_key,
            view.account_name,
            view.user_vid,
            view.wr_ticket,
            view.wr_wrpa,
        ] {
            field_bytes = field_bytes
                .checked_add(field.len())
                .filter(|bytes| *bytes <= Self::MAX_ENCODED_BYTES)
                .ok_or(SourceError::ResponseTooLarge)?;
        }
        struct BoundedBuffer {
            bytes: Vec<u8>,
            limit: usize,
            exceeded: bool,
        }
        impl io::Write for BoundedBuffer {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                let Some(next) = self
                    .bytes
                    .len()
                    .checked_add(data.len())
                    .filter(|len| *len <= self.limit)
                else {
                    self.exceeded = true;
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Encoded account budget exceeded",
                    ));
                };
                let _ = next;
                self.bytes.extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut buffer = BoundedBuffer {
            bytes: Vec::new(),
            limit: Self::MAX_ENCODED_BYTES,
            exceeded: false,
        };
        if serde_json::to_writer(&mut buffer, &view).is_err() {
            return Err(if buffer.exceeded {
                SourceError::ResponseTooLarge
            } else {
                SourceError::InvalidResponse("auth_session_encoding")
            });
        }
        Ok(buffer.bytes)
    }
}

struct EncodedCounter {
    bytes: usize,
    limit: usize,
    exceeded: bool,
}

impl EncodedCounter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: 0,
            limit,
            exceeded: false,
        }
    }
}

impl io::Write for EncodedCounter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let Some(next) = self
            .bytes
            .checked_add(bytes.len())
            .filter(|bytes| *bytes <= self.limit)
        else {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Encoded account budget exceeded",
            ));
        };
        self.bytes = next;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
