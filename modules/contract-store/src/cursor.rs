use crate::timestamp;
use base64::{
    Engine,
    alphabet::STANDARD,
    engine::{GeneralPurpose, GeneralPurposeConfig, general_purpose::URL_SAFE_NO_PAD},
};
use chrono::{DateTime, FixedOffset};
use flaggo_contract::{ContractResourceId, ResourceScope, digests::is_sha256_digest};

#[derive(Debug, thiserror::Error)]
#[error("Invalid storage cursor.")]
pub struct InvalidCursor;

pub fn encode_catalog(
    resource: &ContractResourceId,
    digest: &str,
) -> Result<String, InvalidCursor> {
    let key = resource.resource_key().map_err(|_| InvalidCursor)?;
    Ok(URL_SAFE_NO_PAD.encode(format!("{key}\n{digest}")))
}

pub fn decode_catalog(
    scope: &ResourceScope,
    cursor: &str,
) -> Result<(String, String), InvalidCursor> {
    let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| InvalidCursor)?;
    let payload = std::str::from_utf8(&bytes).map_err(|_| InvalidCursor)?;
    let (key, digest) = payload.rsplit_once('\n').ok_or(InvalidCursor)?;
    let resource = ContractResourceId::from_resource_key(key).map_err(|_| InvalidCursor)?;
    if &resource.scope != scope || !is_sha256_digest(digest) {
        return Err(InvalidCursor);
    }
    Ok((resource.name, digest.into()))
}

pub fn encode(
    time: DateTime<FixedOffset>,
    digest: &str,
) -> Result<String, timestamp::TimestampError> {
    Ok(URL_SAFE_NO_PAD.encode(format!("{}\n{digest}", timestamp::format_exact(time)?)))
}

pub fn decode(cursor: &str) -> Result<(String, String), InvalidCursor> {
    let mut padded = cursor.replace('-', "+").replace('_', "/");
    padded.extend(std::iter::repeat_n('=', (4 - padded.len() % 4) % 4));
    let filtered: String = padded
        .chars()
        .filter(|ch| !matches!(ch, ' ' | '\t' | '\r' | '\n'))
        .collect();
    let bytes = GeneralPurpose::new(
        &STANDARD,
        GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
    )
    .decode(filtered)
    .map_err(|_| InvalidCursor)?;
    let payload = String::from_utf8_lossy(&bytes);
    let (time, digest) = payload.split_once('\n').ok_or(InvalidCursor)?;
    if !is_sha256_digest(digest) {
        return Err(InvalidCursor);
    }
    let time = timestamp::parse_exact(time).map_err(|_| InvalidCursor)?;
    Ok((
        timestamp::format_exact(time).map_err(|_| InvalidCursor)?,
        digest.into(),
    ))
}
