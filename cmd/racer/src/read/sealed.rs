//! Sealed pages: ciphertext a host-read sink authenticates and decrypts on the
//! CPU straight into the client's mapping.
//!
//! A host-read asks its range stream for sealed pages
//! ([`super::range_stream::RangeStream::set_sealed`]). Pages that are verified
//! plaintext in memory still arrive as [`Fetched::Page`], and so do pages that
//! the CPU had to produce anyway (origin fills, which encrypt) or that another
//! reader authenticated first. Every other page arrives as a [`SealedPage`]:
//! the envelope, the AAD, the XAES-derived page key, and the ciphertext in host
//! memory.
//!
//! The derived key is wiped on drop and is never logged: [`SealedPage`] has no
//! `Debug` implementation.

use crate::error::Error;
use crate::error::Result;
use crate::memory::PageResult;
use crate::memory::UnverifiedPage;
use crate::model::ObjectMetadata;
use crate::model::PageEnvelope;
use crate::model::PageId;
use crate::store::ReadToken;
use std::sync::Arc;

/// Largest page AAD accepted by the sealed-page format.
const MAX_AAD: usize = 4096;

/// Where a host-read sink decrypts sealed pages on the CPU.
#[derive(Clone)]
pub struct SealedTarget {
    /// The mapping, and the file offset the range's first byte lands at.
    /// Used to find each page's destination NUMA node before it is fetched.
    pub(crate) destination: Option<(Arc<crate::client::direct::HostMapping>, u64)>,
}

impl SealedTarget {
    /// A target for a host-read sink that decrypts into the client's file.
    #[cfg(test)]
    pub(crate) fn host() -> Self {
        Self { destination: None }
    }

    /// For a CPU decrypt into `mapping`, where the range's first byte lands
    /// at file offset `offset`.
    pub(crate) fn host_into(mapping: Arc<crate::client::direct::HostMapping>, offset: u64) -> Self {
        Self {
            destination: Some((mapping, offset)),
        }
    }

    /// NUMA node of the destination of page `number` of `range`, when the
    /// target maps the destination and a page is resident there.
    pub(crate) fn destination_node(
        &self,
        range: &crate::model::ResolvedRange,
        number: crate::model::PageNumber,
    ) -> Option<u16> {
        let (mapping, offset) = self.destination.as_ref()?;
        let slice = range.slice_at(number).ok()??;
        let byte = number
            .0
            .checked_mul(range.page_size().get())?
            .checked_add(u64::from(slice.offset))?;
        mapping.node_at(offset.checked_add(byte.checked_sub(range.start())?)?)
    }
}

/// One fetched window page in sealed mode.
#[allow(clippy::large_enum_variant)] // Pages move unboxed through the mailbox, as `Value::Page` does.
pub enum Fetched {
    /// Verified plaintext.
    Page(PageResult),

    /// Ciphertext for a host-read sink to verify and decrypt on the CPU.
    Sealed(Box<SealedPage>),
}

/// Where a sealed page's ciphertext is.
#[allow(clippy::large_enum_variant)] // Always inside a boxed SealedPage.
pub enum SealedSource {
    /// Ciphertext and tag in host memory: retained, pending, read from disk
    /// through the slab, or received from a peer.
    Host(UnverifiedPage),
}

/// A page that only a host-read sink will authenticate. Nothing here is
/// proof of authenticity: the CPU checks the AEAD tag before it writes.
pub struct SealedPage {
    pub metadata: ObjectMetadata,

    pub envelope: PageEnvelope,

    /// `security::page_aad(&envelope)`.
    pub aad: Vec<u8>,

    /// The XAES-derived AES-256-GCM key and nonce. Wiped on drop.
    pub key: racer_crypto::DerivedPageKey,

    pub source: SealedSource,

    /// Empty aligned ciphertext storage for a host-read decrypt to fill in
    /// the same pass, when the source is a registered RDMA buffer. See
    /// `DecryptInto::run`. None leaves the source as it is.
    pub(crate) fused_store: Option<crate::memory::CiphertextBuffer>,
}

/// What a page's owning worker needs to act on a host-read verdict.
#[derive(Clone)]
pub struct SealedReport {
    pub(crate) page: PageId,

    /// The host copy, to drop from memory on failure or persist on success.
    pub(crate) copy: Option<UnverifiedPage>,

    /// The disk mapping a staged copy came from, to drop on failure.
    pub(crate) token: Option<ReadToken>,
}

impl SealedReport {
    /// Swap a registered host copy for the detached copy a fused host-read
    /// decrypt recorded on it, dropping this report's hold on the
    /// registered buffer. Other copies are left as they are.
    pub(crate) fn prefer_retained(&mut self) {
        if let Some(copy) = &mut self.copy
            && let Some(detached) = copy.copy.ciphertext.retained_copy()
        {
            copy.copy.ciphertext = detached;
        }
    }

    /// Whether the owner has anything to act on for this verdict: a host
    /// copy to persist or invalidate, or a disk mapping to drop.
    pub(crate) fn has_owner_state(&self, _passed: bool) -> bool {
        self.copy.is_some() || self.token.is_some()
    }
}

impl SealedPage {
    /// Owner-side facts about where the bytes came from. Cheap: it shares
    /// the ciphertext and copies no secrets.
    pub fn report(&self) -> SealedReport {
        let (copy, token) = match &self.source {
            SealedSource::Host(copy) => (Some(copy.clone()), None),
        };
        SealedReport {
            page: self.page().clone(),
            copy,
            token,
        }
    }

    /// The page identity from the envelope.
    pub fn page(&self) -> &PageId {
        &self.envelope.page
    }

    /// Plaintext bytes in the whole page.
    pub fn plaintext_length(&self) -> u32 {
        self.envelope.plaintext_length
    }

    /// Structural checks only: the identity, lengths and AAD bound agree.
    pub fn validate_for(&self, page: &PageId) -> Result<()> {
        self.metadata.validate()?;
        self.envelope.validate()?;
        if self.page() != page
            || self.metadata.version != page.version
            || self
                .metadata
                .immutable()
                .page_length_in(page, self.envelope.page_size)?
                != self.envelope.plaintext_length
            || self.aad.len() > MAX_AAD
        {
            return Err(Error::CorruptRecord);
        }
        let SealedSource::Host(copy) = &self.source;
        let ciphertext = &copy.copy.ciphertext;
        if ciphertext.envelope() != &self.envelope
            || ciphertext.bytes().len() != self.envelope.ciphertext_length as usize
        {
            return Err(Error::CorruptRecord);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::memory::CiphertextCopy;

    /// A host-sourced sealed page for `result`, with a fixed test key.
    pub(crate) fn sealed(result: &PageResult) -> SealedPage {
        let envelope = result.ciphertext.envelope().clone();
        SealedPage {
            fused_store: None,
            metadata: result.metadata.clone(),
            aad: crate::security::page_aad(&envelope).unwrap_or_default(),
            key: racer_crypto::xaes_derive(
                &crate::test_support::test_vector([7; 32]),
                &envelope.nonce.0,
            ),
            envelope,
            source: SealedSource::Host(UnverifiedPage {
                copy: CiphertextCopy {
                    metadata: result.metadata.clone(),
                    ciphertext: result.ciphertext.clone(),
                },
                disk_token: None,
            }),
        }
    }

    #[test]
    fn validate_checks_identity_lengths_and_aad_bound() {
        use crate::model::*;
        let admission = flow_control::Quotas::new(crate::admission::AdmissionPolicy::new(
            crate::test_support::cluster::config(false).limits,
        ));
        let metadata = ObjectMetadata {
            content_type: None,
            version: ObjectVersion {
                object: ObjectId {
                    cache: racer_wire::control::CacheId(
                        "00000000-0000-4000-8000-000000000001".into(),
                    ),
                    key: CacheKey([0; 32]),
                },
                etag: StrongEtag::test_value("v1"),
            },
            length: 37,
            expires_at: ExpiresAt::from_system_time(std::time::UNIX_EPOCH).unwrap(),
        };
        let result = crate::read::range_stream::tests::page_result(&admission, &metadata, 0);
        let page = result.plaintext.page().clone();
        let mut sealed = sealed(&result);
        sealed.validate_for(&page).unwrap();
        assert_eq!(sealed.plaintext_length(), 37);

        let mut other = page.clone();
        other.number = crate::model::PageNumber(1);
        assert_eq!(sealed.validate_for(&other), Err(Error::CorruptRecord));

        sealed.aad = vec![0; MAX_AAD + 1];
        assert_eq!(sealed.validate_for(&page), Err(Error::CorruptRecord));

        let mut sealed = self::sealed(&result);
        sealed.envelope.plaintext_length += 1;
        sealed.envelope.ciphertext_length += 1;
        assert!(sealed.validate_for(&page).is_err());
    }
}
