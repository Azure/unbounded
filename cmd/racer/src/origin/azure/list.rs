//! Azure Blob Storage `List Blobs` (`?restype=container&comp=list`) XML parser.
//!
//! Parses `<EnumerationResults>` responses without external XML dependencies or
//! recursion, producing canonical schema-1 object identities matching
//! [`super::identity::canonical`].

use super::identity;
use crate::error::{Error, Result};
use crate::model::{CacheKey, ContentType, StrongEtag, parse_decimal};

/// Maximum XML body accepted for one `List Blobs` page (`maxresults=1000`).
pub const MAX_LIST_XML_BYTES: usize = 8 * 1024 * 1024;

/// Maximum element nesting depth accepted in `<EnumerationResults>`.
const MAX_XML_DEPTH: usize = 16;

/// One upstream blob discovered by `List Blobs`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ListedBlob {
    pub key: String,
    pub cache_key: CacheKey,
    pub canonical_metadata: Vec<u8>,
    pub etag: StrongEtag,
    pub length: u64,
    pub content_type: Option<ContentType>,
}

/// One page of `List Blobs` results.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ListedPage {
    pub blobs: Vec<ListedBlob>,
    pub next_marker: Option<String>,
}

#[derive(Default)]
struct RawBlob {
    name: Option<String>,
    deleted: bool,
    has_snapshot: bool,
    not_current: bool,
    is_directory: bool,
    blob_type: Option<String>,
    access_tier: Option<String>,
    archive_status: Option<String>,
    content_encoding: Option<String>,
    content_length: Option<u64>,
    etag: Option<String>,
    content_type: Option<String>,
}

impl RawBlob {
    fn into_listed(self, container: &str, prefix: &str) -> Result<Option<ListedBlob>> {
        if self.deleted || self.has_snapshot || self.not_current || self.is_directory {
            return Ok(None);
        }
        let name = self.name.ok_or(Error::BadGateway)?;
        if !name.starts_with(prefix) {
            return Err(Error::BadGateway);
        }
        if self
            .blob_type
            .as_deref()
            .is_some_and(|kind| kind != "BlockBlob")
            || self.access_tier.as_deref() == Some("Archive")
            || self
                .archive_status
                .as_deref()
                .is_some_and(|status| !status.is_empty())
            || self
                .content_encoding
                .as_deref()
                .is_some_and(|enc| !enc.is_empty() && enc != "identity")
        {
            return Err(Error::Internal);
        }
        let length = self.content_length.ok_or(Error::BadGateway)?;
        let raw_etag = self.etag.ok_or(Error::BadGateway)?;
        let etag = parse_list_etag(raw_etag.trim())?;
        let content_type = match self.content_type.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(value) => {
                Some(ContentType::parse(value.as_bytes()).map_err(|_| Error::BadGateway)?)
            }
        };
        let (canonical_metadata, cache_key) =
            identity::canonical(container, &name, "").map_err(|_| Error::BadGateway)?;
        Ok(Some(ListedBlob {
            key: name,
            cache_key,
            canonical_metadata,
            etag,
            length,
            content_type,
        }))
    }
}

/// Azure `List Blobs` XML may emit strong ETags either quoted (`"0x8DC..."`) or
/// unquoted (`0x8DC...`). Weak ETags (`W/...`) are always rejected.
fn parse_list_etag(raw: &str) -> Result<StrongEtag> {
    if raw.is_empty() || raw.starts_with("W/") || raw.starts_with("w/") {
        return Err(Error::BadGateway);
    }
    if raw.starts_with('"') {
        return StrongEtag::parse(raw.as_bytes()).map_err(|_| Error::BadGateway);
    }
    let quoted = format!("\"{raw}\"");
    StrongEtag::parse(quoted.as_bytes()).map_err(|_| Error::BadGateway)
}

/// Decode XML character and predefined named entities in text content.
fn unescape_xml(raw: &str) -> Result<String> {
    if !raw.contains('&') {
        return Ok(raw.to_owned());
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let semi = after.find(';').ok_or(Error::BadGateway)?;
        let entity = &after[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                let code = u32::from_str_radix(&entity[2..], 16).map_err(|_| Error::BadGateway)?;
                let ch = char::from_u32(code).ok_or(Error::BadGateway)?;
                out.push(ch);
            }
            _ if entity.starts_with('#') => {
                let code = entity[1..].parse::<u32>().map_err(|_| Error::BadGateway)?;
                let ch = char::from_u32(code).ok_or(Error::BadGateway)?;
                out.push(ch);
            }
            _ => return Err(Error::BadGateway),
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Extract the tag name from `<Tag attr="val">` or `<Tag/>`.
fn parse_tag_name(inner: &str) -> Result<(&str, bool)> {
    let trimmed = inner.trim();
    let (body, self_closing) = match trimmed.strip_suffix('/') {
        Some(prefix) => (prefix.trim_end(), true),
        None => (trimmed, false),
    };
    let name_end = body
        .find(|c: char| c.is_ascii_whitespace())
        .unwrap_or(body.len());
    let name = &body[..name_end];
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        return Err(Error::BadGateway);
    }
    Ok((name, self_closing))
}

/// Parse an Azure `<EnumerationResults>` XML body into [`ListedPage`].
pub fn parse_enumeration_results(
    bytes: &[u8],
    container: &str,
    prefix: &str,
) -> Result<ListedPage> {
    if bytes.len() > MAX_LIST_XML_BYTES {
        return Err(Error::BadGateway);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| Error::BadGateway)?;
    let mut cursor = text.strip_prefix('\u{feff}').unwrap_or(text);

    let mut stack: Vec<&str> = Vec::with_capacity(8);
    let mut saw_root = false;
    let mut current_text = String::new();
    let mut current_blob: Option<RawBlob> = None;
    let mut blobs = Vec::new();
    let mut next_marker: Option<String> = None;

    while let Some(lt) = cursor.find('<') {
        let before = &cursor[..lt];
        if !stack.is_empty() && !before.is_empty() {
            current_text.push_str(&unescape_xml(before)?);
        } else if stack.is_empty() && !before.trim().is_empty() {
            return Err(Error::BadGateway);
        }

        let after_lt = &cursor[lt + 1..];
        if let Some(body) = after_lt.strip_prefix("!--") {
            let end = body.find("-->").ok_or(Error::BadGateway)?;
            cursor = &body[end + 3..];
            continue;
        }
        if let Some(body) = after_lt.strip_prefix("![CDATA[") {
            let end = body.find("]]>").ok_or(Error::BadGateway)?;
            if stack.is_empty() {
                return Err(Error::BadGateway);
            }
            current_text.push_str(&body[..end]);
            cursor = &body[end + 3..];
            continue;
        }
        if let Some(body) = after_lt.strip_prefix('?') {
            let end = body.find("?>").ok_or(Error::BadGateway)?;
            cursor = &body[end + 2..];
            continue;
        }
        if after_lt.starts_with('!') {
            // Reject DOCTYPE / entity declarations.
            return Err(Error::BadGateway);
        }

        let gt = after_lt.find('>').ok_or(Error::BadGateway)?;
        let raw_tag = &after_lt[..gt];
        cursor = &after_lt[gt + 1..];

        if let Some(close_raw) = raw_tag.strip_prefix('/') {
            let close_name = close_raw.trim();
            let open_name = stack.pop().ok_or(Error::BadGateway)?;
            if open_name != close_name {
                return Err(Error::BadGateway);
            }
            finish_element(
                &stack,
                open_name,
                &mut current_text,
                &mut current_blob,
                &mut blobs,
                &mut next_marker,
                container,
                prefix,
            )?;
            continue;
        }

        let (name, self_closing) = parse_tag_name(raw_tag)?;
        if stack.is_empty() {
            if saw_root || name != "EnumerationResults" {
                return Err(Error::BadGateway);
            }
            saw_root = true;
        }
        if stack.len() >= MAX_XML_DEPTH {
            return Err(Error::BadGateway);
        }

        current_text.clear();
        if stack.as_slice() == ["EnumerationResults", "Blobs"] && name == "Blob" {
            current_blob = Some(RawBlob::default());
        }

        if self_closing {
            finish_element(
                &stack,
                name,
                &mut current_text,
                &mut current_blob,
                &mut blobs,
                &mut next_marker,
                container,
                prefix,
            )?;
        } else {
            stack.push(name);
        }
    }

    if !cursor.trim().is_empty() || !saw_root || !stack.is_empty() {
        return Err(Error::BadGateway);
    }

    Ok(ListedPage { blobs, next_marker })
}

#[allow(clippy::too_many_arguments)]
fn finish_element(
    parent_path: &[&str],
    name: &str,
    current_text: &mut String,
    current_blob: &mut Option<RawBlob>,
    blobs: &mut Vec<ListedBlob>,
    next_marker: &mut Option<String>,
    container: &str,
    prefix: &str,
) -> Result<()> {
    let value = std::mem::take(current_text);
    match (parent_path, name) {
        (["EnumerationResults"], "NextMarker") => {
            if !value.is_empty() {
                *next_marker = Some(value);
            }
        }
        (["EnumerationResults", "Blobs"], "Blob") => {
            if let Some(raw) = current_blob.take()
                && let Some(listed) = raw.into_listed(container, prefix)?
            {
                blobs.push(listed);
            }
        }
        (["EnumerationResults", "Blobs", "Blob"], "Name") => {
            if let Some(blob) = current_blob.as_mut() {
                blob.name = Some(value);
            }
        }
        (["EnumerationResults", "Blobs", "Blob"], "Deleted") => {
            if let Some(blob) = current_blob.as_mut()
                && value.trim() == "true"
            {
                blob.deleted = true;
            }
        }
        (["EnumerationResults", "Blobs", "Blob"], "Snapshot") => {
            if let Some(blob) = current_blob.as_mut()
                && !value.trim().is_empty()
            {
                blob.has_snapshot = true;
            }
        }
        (["EnumerationResults", "Blobs", "Blob"], "IsCurrentVersion") => {
            if let Some(blob) = current_blob.as_mut()
                && value.trim() == "false"
            {
                blob.not_current = true;
            }
        }
        (["EnumerationResults", "Blobs", "Blob", "Properties"], "Content-Length") => {
            if let Some(blob) = current_blob.as_mut() {
                let parsed =
                    parse_decimal(value.trim().as_bytes()).map_err(|_| Error::BadGateway)?;
                blob.content_length = Some(parsed);
            }
        }
        (["EnumerationResults", "Blobs", "Blob", "Properties"], "Etag" | "ETag") => {
            if let Some(blob) = current_blob.as_mut() {
                blob.etag = Some(value);
            }
        }
        (["EnumerationResults", "Blobs", "Blob", "Properties"], "Content-Type") => {
            if let Some(blob) = current_blob.as_mut() {
                blob.content_type = Some(value);
            }
        }
        (["EnumerationResults", "Blobs", "Blob", "Properties"], "ResourceType") => {
            if let Some(blob) = current_blob.as_mut()
                && value.trim() == "directory"
            {
                blob.is_directory = true;
            }
        }
        (["EnumerationResults", "Blobs", "Blob", "Properties"], "BlobType") => {
            if let Some(blob) = current_blob.as_mut() {
                blob.blob_type = Some(value.trim().to_owned());
            }
        }
        (["EnumerationResults", "Blobs", "Blob", "Properties"], "AccessTier") => {
            if let Some(blob) = current_blob.as_mut() {
                blob.access_tier = Some(value.trim().to_owned());
            }
        }
        (["EnumerationResults", "Blobs", "Blob", "Properties"], "ArchiveStatus") => {
            if let Some(blob) = current_blob.as_mut() {
                blob.archive_status = Some(value.trim().to_owned());
            }
        }
        (["EnumerationResults", "Blobs", "Blob", "Properties"], "Content-Encoding") => {
            if let Some(blob) = current_blob.as_mut() {
                blob.content_encoding = Some(value.trim().to_owned());
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_blobs_entities_unquoted_etag_and_next_marker() {
        let xml = "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>\
            <EnumerationResults ServiceEndpoint=\"https://acct.blob.core.windows.net/\" ContainerName=\"models\">\
              <Prefix>llama/</Prefix>\
              <Blobs>\
                <Blob>\
                  <Name>llama/weights &amp; &lt;01&gt; &#x96EA;.bin</Name>\
                  <Properties>\
                    <Content-Length>33554432</Content-Length>\
                    <Etag>0x8DC111122223333</Etag>\
                    <Content-Type>application/octet-stream</Content-Type>\
                    <BlobType>BlockBlob</BlobType>\
                  </Properties>\
                </Blob>\
                <Blob>\
                  <Name>llama/empty</Name>\
                  <Properties>\
                    <Content-Length>0</Content-Length>\
                    <ETag>&quot;0x8DC4444&quot;</ETag>\
                  </Properties>\
                </Blob>\
                <Blob>\
                  <Name>llama/dir</Name>\
                  <Properties>\
                    <Content-Length>0</Content-Length>\
                    <Etag>0x8DC5555</Etag>\
                    <ResourceType>directory</ResourceType>\
                  </Properties>\
                </Blob>\
                <Blob>\
                  <Name>llama/deleted</Name>\
                  <Deleted>true</Deleted>\
                  <Properties>\
                    <Content-Length>10</Content-Length>\
                    <Etag>0x8DC6666</Etag>\
                  </Properties>\
                </Blob>\
              </Blobs>\
              <NextMarker>2!84!MDAwMDE=</NextMarker>\
            </EnumerationResults>";

        let page = parse_enumeration_results(xml.as_bytes(), "models", "llama/").unwrap();
        assert_eq!(page.next_marker.as_deref(), Some("2!84!MDAwMDE="));
        assert_eq!(page.blobs.len(), 2);

        let expected_key = "llama/weights & <01> \u{96ea}.bin";
        let (expected_meta, expected_cache_key) =
            identity::canonical("models", expected_key, "").unwrap();
        assert_eq!(page.blobs[0].key, expected_key);
        assert_eq!(page.blobs[0].cache_key, expected_cache_key);
        assert_eq!(page.blobs[0].canonical_metadata, expected_meta);
        assert_eq!(page.blobs[0].length, 33_554_432);
        assert_eq!(page.blobs[0].etag.as_bytes(), b"\"0x8DC111122223333\"");

        assert_eq!(page.blobs[1].key, "llama/empty");
        assert_eq!(page.blobs[1].length, 0);
        assert_eq!(page.blobs[1].etag.as_bytes(), b"\"0x8DC4444\"");
    }

    #[test]
    fn empty_blobs_and_empty_next_marker_succeed() {
        let xml = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\
            <EnumerationResults><Blobs /><NextMarker /></EnumerationResults>";
        let page = parse_enumeration_results(xml, "models", "none/").unwrap();
        assert!(page.blobs.is_empty());
        assert!(page.next_marker.is_none());
    }

    #[test]
    fn rejects_wrong_prefix_archive_and_malformed_xml() {
        let wrong_prefix = b"<EnumerationResults><Blobs><Blob>\
            <Name>other/a</Name>\
            <Properties><Content-Length>1</Content-Length><Etag>0x1</Etag></Properties>\
            </Blob></Blobs></EnumerationResults>";
        assert_eq!(
            parse_enumeration_results(wrong_prefix, "models", "llama/"),
            Err(Error::BadGateway)
        );

        let archived = b"<EnumerationResults><Blobs><Blob>\
            <Name>llama/a</Name>\
            <Properties><Content-Length>1</Content-Length><Etag>0x1</Etag><AccessTier>Archive</AccessTier></Properties>\
            </Blob></Blobs></EnumerationResults>";
        assert_eq!(
            parse_enumeration_results(archived, "models", "llama/"),
            Err(Error::Internal)
        );

        let doctype = b"<!DOCTYPE html><EnumerationResults/>";
        assert_eq!(
            parse_enumeration_results(doctype, "models", "llama/"),
            Err(Error::BadGateway)
        );
    }
}
