use super::*;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const MANIFEST: &str = "binding.json";
pub(super) const MAX_MANIFEST: u64 = 256 * 1024;
// Keep the historical 256 KiB budget and give cumulative consent evidence
// a separate, bounded allowance. Renewing a grant keeps that evidence.
const CONSENT_HISTORY_ALLOWANCE: u64 = 32 * 1024;
const RETIREMENT_UUID_BYTES: u64 = 39;
// A legacy grant may lack both the attestation and the acknowledged offer.
// In compact JSON their first publication costs 81 and 47 bytes.
const HANDSHAKE_UPGRADE_BYTES: u64 = 128;
// Reading compact UUIDs and writing them hyphenated can add four bytes per
// 35 input bytes. A scrubbed legacy manifest can use this migration space.
pub(super) const MAX_WITHDRAWN_MANIFEST: u64 =
    MAX_MANIFEST + CONSENT_HISTORY_ALLOWANCE + 36 * 1024;
pub(super) const MAX_MARKDOWN: u64 = 256 * 1024;
pub(super) const MAX_FILES: usize = 256;
const MAX_LANE_BYTES: usize = 4 * 1024 * 1024;
pub(super) const LANE_BYTE_BUDGET: Error = Error::Invalid("REQ lane exceeds its byte budget");
const FORMAT: u32 = 2;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    binding: Binding,
    // Opaque consent generation of the sender grant, symmetric with the
    // recipient acknowledgement: an already queued offer cannot restore a
    // revoked grant, because withdrawal retires the consent itself in the
    // lane's retired set rather than flipping a flag.
    consent: uuid::Uuid,
    /// Opaque token attesting the exact visibility posture the sender
    /// consented under — anchor and both endpoint visibilities together,
    /// not just the writer's own. Absent in lanes written before the
    /// attestation binding: absence is UNKNOWN, never a private consent,
    /// so an upgraded pair cannot complete a handshake until both writers
    /// attest, and one attestation that predates a re-approval cannot
    /// satisfy the local writer's gate either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attestation: Option<Revision>,
    /// Accepted on decode so a pre-attestation lane still parses, never
    /// read: the legacy writer-visibility enum is not evidence of the
    /// reviewed posture, so every legacy lane attests nothing whatever
    /// this field claims, and heals on the owning writer's next pass.
    #[serde(default, skip_serializing, rename = "audience")]
    #[allow(dead_code)]
    legacy_audience: Option<Audience>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Acknowledgement {
    binding: Binding,
    // Opaque consent generation so an already queued acknowledgement cannot
    // restore a revoked grant. No account metadata or project contents.
    consent: uuid::Uuid,
    /// The exact offer consent this acknowledgement answers. A renewed
    /// sender offer carries a fresh consent, so a pre-renewal
    /// acknowledgement — however live its own grant — never satisfies the
    /// new handshake: delivery waits for the recipient to acknowledge the
    /// standing offer. Legacy lanes decode with the nil consent, which
    /// matches nothing and heals on the recipient's next pass.
    #[serde(default, skip_serializing_if = "uuid::Uuid::is_nil")]
    offer: uuid::Uuid,
    /// Symmetric attestation of the recipient's consented visibility
    /// posture. The handshake is valid only while both attestations are
    /// present, equal to each other and equal to the evaluating writer's
    /// own current approved posture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attestation: Option<Revision>,
    /// Same legacy acceptance as the offer: parsed, never trusted.
    #[serde(default, skip_serializing, rename = "audience")]
    #[allow(dead_code)]
    legacy_audience: Option<Audience>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    state: Wire,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Wire {
    Sender {
        offer: Offer,
        revoked_consents: Vec<uuid::Uuid>,
        requests: Vec<Sent>,
    },
    Recipient {
        acknowledgement: Acknowledgement,
        revoked_consents: Vec<uuid::Uuid>,
        requests: Vec<Received>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sent {
    name: ReqName,
    #[serde(skip_serializing_if = "Option::is_none")]
    active: Option<Revision>,
    retired: Vec<Retired>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Retired {
    body: Revision,
    // None = superseded, not authorized for REQ teardown.
    #[serde(skip_serializing_if = "Option::is_none")]
    closed_via: Option<CloseVia>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Received {
    name: ReqName,
    #[serde(skip_serializing_if = "Option::is_none")]
    response: Option<Receipt>,
    absent: Vec<Revision>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    body: Revision,
    markdown: Revision,
}

#[derive(Clone, Eq, PartialEq)]
pub(super) struct Lane {
    wire: Wire,
    markdown: BTreeMap<String, String>,
}

impl Lane {
    pub(super) fn new(approval: &Approval, attestation: Revision) -> Self {
        let binding = &approval.binding;
        let wire = match approval.side {
            Side::Sender => Wire::Sender {
                offer: Offer {
                    binding: binding.clone(),
                    consent: approval.consent,
                    attestation: Some(attestation),
                    legacy_audience: None,
                },
                revoked_consents: Vec::new(),
                requests: Vec::new(),
            },
            Side::Recipient => Wire::Recipient {
                acknowledgement: Acknowledgement {
                    binding: binding.clone(),
                    consent: approval.consent,
                    offer: uuid::Uuid::nil(),
                    attestation: Some(attestation),
                    legacy_audience: None,
                },
                revoked_consents: Vec::new(),
                requests: Vec::new(),
            },
        };
        Self {
            wire,
            markdown: BTreeMap::new(),
        }
    }

    pub(super) fn decode(
        binding: &Binding,
        side: Side,
        key: &str,
        mut files: BTreeMap<String, Vec<u8>>,
    ) -> Result<Self> {
        if files.len() > MAX_FILES || files.values().map(Vec::len).sum::<usize>() > MAX_LANE_BYTES {
            return Err(Error::Invalid("REQ lane exceeds its byte or file budget"));
        }
        let manifest = files
            .remove(MANIFEST)
            .ok_or(Error::Invalid("REQ binding is absent"))?;
        if manifest.len() as u64 > MAX_WITHDRAWN_MANIFEST {
            return Err(Error::Invalid("REQ binding exceeds its byte budget"));
        }
        let Manifest { format, state } = serde_json::from_slice(&manifest)
            .map_err(|_| Error::Invalid("invalid typed REQ binding"))?;
        if format != FORMAT
            || state.side() != side
            || state.binding().key()? != key
            || state.binding() != binding
        {
            return Err(Error::Invalid(
                "REQ wire does not match the exact canonical binding and writer",
            ));
        }
        let markdown = files
            .into_iter()
            .map(|(name, bytes)| {
                markdown_len(bytes.len())?;
                let value = String::from_utf8(bytes)
                    .map_err(|_| Error::Invalid("REQ Markdown is not UTF-8"))?;
                if value.contains('\0') {
                    return Err(Error::Invalid("REQ Markdown contains NUL"));
                }
                Ok((name, value))
            })
            .collect::<Result<_>>()?;
        let lane = Self {
            wire: state,
            markdown,
        };
        lane.validate()?;
        if manifest.len() as u64 > lane.manifest_limit() {
            return Err(Error::Invalid("REQ binding exceeds its byte budget"));
        }
        Ok(lane)
    }

    fn manifest_limit(&self) -> u64 {
        if self.markdown.is_empty() && self.active_consent().is_none() {
            return MAX_WITHDRAWN_MANIFEST;
        }
        if self.revoked_consents().is_empty() {
            return MAX_MANIFEST;
        }
        let history = self.revoked_consents().len() as u64 * RETIREMENT_UUID_BYTES;
        MAX_MANIFEST + (history + HANDSHAKE_UPGRADE_BYTES).min(CONSENT_HISTORY_ALLOWANCE)
    }

    pub(super) fn encode(&self) -> Result<BTreeMap<String, Vec<u8>>> {
        self.validate()?;
        let manifest = serde_json::to_vec(&Manifest {
            format: FORMAT,
            state: self.wire.clone(),
        })
        .map_err(|_| Error::Invalid("cannot encode REQ binding"))?;
        if manifest.len() as u64 > self.manifest_limit()
            || manifest.len() + self.markdown.values().map(String::len).sum::<usize>()
                > MAX_LANE_BYTES
        {
            return Err(LANE_BYTE_BUDGET);
        }
        let mut files = self
            .markdown
            .iter()
            .map(|(name, markdown)| (name.clone(), markdown.as_bytes().to_vec()))
            .collect::<BTreeMap<_, _>>();
        files.insert(MANIFEST.into(), manifest);
        Ok(files)
    }

    fn validate(&self) -> Result<()> {
        self.wire.binding().validate()?;
        let mut names = BTreeSet::new();
        let mut files = BTreeSet::new();
        let mut prior: Option<&ReqName> = None;
        match &self.wire {
            Wire::Sender {
                offer,
                revoked_consents,
                requests,
            } => {
                if offer.consent.is_nil()
                    || revoked_consents.iter().any(uuid::Uuid::is_nil)
                    || revoked_consents.windows(2).any(|pair| pair[0] >= pair[1])
                {
                    return Err(Error::Invalid("invalid REQ offer consent history"));
                }
                for row in requests {
                    check_name(&mut names, prior, &row.name)?;
                    prior = Some(&row.name);
                    if (row.active.is_none() && row.retired.is_empty())
                        || row.retired.windows(2).any(|w| w[0].body >= w[1].body)
                        || row
                            .retired
                            .iter()
                            .any(|old| Some(&old.body) == row.active.as_ref())
                    {
                        return Err(Error::Invalid("invalid REQ sender revision history"));
                    }
                    if let Some(active) = &row.active {
                        self.check_markdown(row.name.as_str(), active)?;
                        files.insert(row.name.as_str().to_owned());
                    }
                }
            }
            Wire::Recipient {
                acknowledgement,
                revoked_consents,
                requests,
            } => {
                if acknowledgement.consent.is_nil()
                    || revoked_consents.iter().any(uuid::Uuid::is_nil)
                    || revoked_consents.windows(2).any(|pair| pair[0] >= pair[1])
                {
                    return Err(Error::Invalid(
                        "invalid REQ acknowledgement consent history",
                    ));
                }
                for row in requests {
                    check_name(&mut names, prior, &row.name)?;
                    prior = Some(&row.name);
                    if (row.response.is_none() && row.absent.is_empty())
                        || row.absent.windows(2).any(|w| w[0] >= w[1])
                        || row
                            .response
                            .as_ref()
                            .is_some_and(|r| row.absent.contains(&r.body))
                    {
                        return Err(Error::Invalid("invalid REQ recipient revision history"));
                    }
                    if let Some(receipt) = &row.response {
                        let file = row.name.response_name();
                        self.check_markdown(&file, &receipt.markdown)?;
                        files.insert(file);
                    }
                }
            }
        }
        if files.len() + 1 > MAX_FILES || files.len() != self.markdown.len() {
            return Err(Error::Invalid("unbound or excessive REQ lane contents"));
        }
        Ok(())
    }

    fn check_markdown(&self, file: &str, hash: &Revision) -> Result<()> {
        let text = self
            .markdown
            .get(file)
            .ok_or(Error::Invalid("REQ binding references absent Markdown"))?;
        markdown_len(text.len())?;
        if text.contains('\0') || &Revision::of(text.as_bytes()) != hash {
            return Err(Error::Invalid(
                "REQ Markdown does not match its bound revision",
            ));
        }
        Ok(())
    }

    fn sent(&self, name: &ReqName) -> Option<&Sent> {
        match &self.wire {
            Wire::Sender { requests, .. } => {
                find(requests, name, |r| &r.name).ok().map(|i| &requests[i])
            }
            _ => None,
        }
    }

    fn received(&self, name: &ReqName) -> Option<&Received> {
        match &self.wire {
            Wire::Recipient { requests, .. } => {
                find(requests, name, |r| &r.name).ok().map(|i| &requests[i])
            }
            _ => None,
        }
    }

    pub(super) fn names(&self) -> impl Iterator<Item = &ReqName> {
        let (sent, received): (&[Sent], &[Received]) = match &self.wire {
            Wire::Sender { requests, .. } => (requests, &[]),
            Wire::Recipient { requests, .. } => (&[], requests),
        };
        sent.iter()
            .map(|r| &r.name)
            .chain(received.iter().map(|r| &r.name))
    }

    fn revoked_consents(&self) -> &[uuid::Uuid] {
        match &self.wire {
            Wire::Sender {
                revoked_consents, ..
            }
            | Wire::Recipient {
                revoked_consents, ..
            } => revoked_consents,
        }
    }

    /// Whether this exact consent is retired on the lane, sender or
    /// recipient. Retirement of the grant, not the lane's appearance, is
    /// what a still-active copy of the approval must never cross.
    pub(super) fn retires(&self, consent: uuid::Uuid) -> bool {
        self.revoked_consents().binary_search(&consent).is_ok()
    }

    /// The attestation the lane's standing offer or acknowledgement was
    /// published under, or None when a pre-attestation lane is decoded.
    /// The handshake compares the two sides and the local approval: only
    /// present, mutually equal and locally current attestations mean both
    /// operators consented under the same visibility posture.
    fn attestation(&self) -> Option<&Revision> {
        match &self.wire {
            Wire::Sender { offer, .. } => offer.attestation.as_ref(),
            Wire::Recipient {
                acknowledgement, ..
            } => acknowledgement.attestation.as_ref(),
        }
    }

    /// Delivery requires an acknowledgement of the exact live offer and
    /// both writers attesting the evaluating writer's current posture.
    fn handshake_current(
        sender: Option<&Lane>,
        recipient: Option<&Lane>,
        local: &Revision,
    ) -> bool {
        let (Some(sender), Some(recipient)) = (sender, recipient) else {
            return false;
        };
        sender.active_offer()
            && sender
                .active_consent()
                .is_some_and(|consent| recipient.acknowledges(consent))
            && sender.attestation() == Some(local)
            && recipient.attestation() == Some(local)
    }

    pub(super) fn active_consent(&self) -> Option<uuid::Uuid> {
        match &self.wire {
            Wire::Recipient {
                acknowledgement, ..
            } => Some(acknowledgement.consent),
            Wire::Sender { offer, .. } => Some(offer.consent),
        }
        .filter(|consent| !self.retires(*consent))
    }

    pub(super) fn approved_recipient(&self, approval: &Approval) -> bool {
        self.active_consent() == Some(approval.consent)
    }

    /// Symmetric sender check: delivery on this lane is this approval's own
    /// only when the standing offer names exactly its consent.
    pub(super) fn approved_sender(&self, approval: &Approval) -> bool {
        matches!(&self.wire, Wire::Sender { .. }) && self.active_consent() == Some(approval.consent)
    }

    /// Whether this lane's live acknowledgement answers exactly the standing
    /// offer consent. A renewed sender grant requires a new acknowledgement.
    pub(super) fn acknowledges(&self, offer: uuid::Uuid) -> bool {
        !offer.is_nil()
            && matches!(&self.wire, Wire::Recipient { acknowledgement, .. }
                if acknowledgement.offer == offer)
            && self.active_consent().is_some()
    }

    pub(super) fn active_offer(&self) -> bool {
        matches!(&self.wire, Wire::Sender { .. }) && self.active_consent().is_some()
    }
}

fn check_name(names: &mut BTreeSet<String>, prior: Option<&ReqName>, name: &ReqName) -> Result<()> {
    if prior.is_some_and(|p| p >= name) || !names.insert(name.as_str().to_lowercase()) {
        return Err(Error::Invalid("duplicate or unordered REQ filename"));
    }
    Ok(())
}

impl Wire {
    fn binding(&self) -> &Binding {
        match self {
            Self::Sender { offer, .. } => &offer.binding,
            Self::Recipient {
                acknowledgement, ..
            } => &acknowledgement.binding,
        }
    }

    fn side(&self) -> Side {
        match self {
            Self::Sender { .. } => Side::Sender,
            Self::Recipient { .. } => Side::Recipient,
        }
    }
}

pub(super) fn progress(
    sender: Option<&Lane>,
    recipient: Option<&Lane>,
    attestation: &Revision,
    name: &ReqName,
) -> Progress {
    let acknowledged = Lane::handshake_current(sender, recipient, attestation);
    let Some((sender, sent)) = sender.and_then(|lane| Some((lane, lane.sent(name)?))) else {
        return Progress {
            acknowledged,
            ..Progress::default()
        };
    };
    let received = recipient.and_then(|r| r.received(name));
    let request = |body: &Revision| RequestRevision {
        binding: sender.wire.binding().clone(),
        name: name.clone(),
        body: body.clone(),
    };
    let open = sent.active.as_ref().filter(|_| acknowledged).map(|body| {
        let response = received.and_then(|row| row.response.as_ref());
        OpenRequest {
            request: request(body),
            markdown: sender.markdown[name.as_str()].clone(),
            response: response.filter(|r| &r.body == body).map(|r| Document {
                revision: r.markdown.clone(),
                markdown: recipient.expect("received lane exists").markdown[&name.response_name()]
                    .clone(),
            }),
            stale_response: response
                .filter(|r| &r.body != body)
                .map(|r| r.markdown.clone()),
        }
    });
    let retired = sent.retired.iter().map(|r| r.body.clone()).collect();
    let closed = sent
        .retired
        .iter()
        .filter_map(|r| {
            Some(ClosedRequest {
                closure: Closure {
                    request: request(&r.body),
                    via: r.closed_via?,
                },
                recipient_absent: received.is_some_and(|row| row.absent.contains(&r.body)),
            })
        })
        .collect();
    Progress {
        acknowledged,
        open,
        closed,
        retired,
    }
}

pub(super) fn apply(
    approval: &Approval,
    attestation: &Revision,
    own: Option<&Lane>,
    peer: Option<&Lane>,
    action: Action<'_>,
) -> Result<Lane> {
    let side = approval.side;
    let binding = &approval.binding;
    let mut next = own
        .cloned()
        .unwrap_or_else(|| Lane::new(approval, attestation.clone()));
    if matches!(action, Action::Offer) && side == Side::Sender {
        if let Wire::Sender {
            offer,
            revoked_consents,
            ..
        } = &mut next.wire
        {
            if revoked_consents.binary_search(&approval.consent).is_ok() {
                return Err(Error::Invalid(
                    "revoked REQ offer requires renewed local consent",
                ));
            }
            if offer.consent != approval.consent
                && revoked_consents.binary_search(&offer.consent).is_err()
            {
                return Err(Error::Invalid(
                    "REQ route already has a different active sender consent",
                ));
            }
            preserve_attestation(offer.consent, &offer.attestation, approval, attestation)?;
            offer.consent = approval.consent;
            offer.attestation = Some(attestation.clone());
            offer.legacy_audience = None;
        }
        return Ok(next);
    }
    // Withdrawal is not conditioned on a published lane: consent that was
    // approved locally but never reached the wire must still be retired
    // there, or a still-active copy of the approval could create the first
    // acknowledgement/offer later with an empty retired set.
    if matches!(action, Action::WithdrawOffer) && side == Side::Sender {
        if let Wire::Sender {
            offer,
            revoked_consents,
            requests,
        } = &mut next.wire
        {
            // Retire this approval's own grant durably, even when it never
            // reached the wire or the lane is already withdrawn: a retry of
            // the same withdrawal is idempotent, while a distinct renewed
            // grant revoked before its first re-offer still moves the
            // retired set, so an already-bound retry of another installation
            // cannot reopen the lane afterwards.
            if let Err(i) = revoked_consents.binary_search(&approval.consent) {
                revoked_consents.insert(i, approval.consent);
            }
            // Withdrawal retires the consent, not the proof of what was
            // already closed. The scrub happens exactly when the standing
            // offer's consent is retired; a lane left active under a
            // different consent keeps its rows, symmetric with the
            // recipient side. Active bodies lose their delivery and retire
            // without teardown authority; the retired history keeps exact
            // close evidence so an offline recipient can still settle its
            // teardown once consent is renewed. Markdown itself never stays
            // served at the ref tip after revocation.
            if revoked_consents.binary_search(&offer.consent).is_ok() {
                for row in requests.iter_mut() {
                    if let Some(body) = row.active.take() {
                        if let Err(i) = row.retired.binary_search_by(|r| r.body.cmp(&body)) {
                            row.retired.insert(i, Retired {
                                body,
                                closed_via: None,
                            });
                        }
                    }
                }
                next.markdown = BTreeMap::new();
            }
        }
        return Ok(next);
    }
    if matches!(action, Action::Acknowledge)
        && side == Side::Recipient
        && peer.is_some_and(Lane::active_offer)
    {
        let standing_offer = peer.and_then(Lane::active_consent);
        if let Wire::Recipient {
            acknowledgement,
            revoked_consents,
            ..
        } = &mut next.wire
        {
            if revoked_consents.binary_search(&approval.consent).is_ok() {
                return Err(Error::Invalid(
                    "revoked REQ acknowledgement requires renewed local consent",
                ));
            }
            if acknowledgement.consent != approval.consent
                && revoked_consents
                    .binary_search(&acknowledgement.consent)
                    .is_err()
            {
                return Err(Error::Invalid(
                    "REQ route already has a different active recipient consent",
                ));
            }
            preserve_attestation(
                acknowledgement.consent,
                &acknowledgement.attestation,
                approval,
                attestation,
            )?;
            acknowledgement.consent = approval.consent;
            acknowledgement.attestation = Some(attestation.clone());
            acknowledgement.legacy_audience = None;
            // Bind the answer to the exact standing offer: a later renewal
            // of the sender consent invalidates this acknowledgement for
            // handshake purposes until it is re-published.
            if let Some(consent) = standing_offer {
                acknowledgement.offer = consent;
            }
        }
        return Ok(next);
    }
    if matches!(action, Action::RevokeAcknowledgement) && side == Side::Recipient {
        if let Wire::Recipient {
            acknowledgement,
            revoked_consents,
            requests,
        } = &mut next.wire
        {
            // Record the revoked consent itself even when it never reached
            // the wire (revoked again before the first renewed
            // acknowledgement): a still-active copy of it must not
            // acknowledge later. A different live acknowledgement belongs to
            // its own approval and stays active; retiring this approval's
            // consent neither needs nor touches it.
            if let Err(i) = revoked_consents.binary_search(&approval.consent) {
                revoked_consents.insert(i, approval.consent);
            }
            // Same retirement as the sender withdrawal: while the lane's
            // acknowledgement is retired, no response Markdown stays served
            // at the ref tip. Absence receipts are revision-bound evidence,
            // not content; they survive so completed teardown stays provable
            // after a renewal. A lane left active under a different consent
            // keeps its rows.
            if revoked_consents
                .binary_search(&acknowledgement.consent)
                .is_ok()
            {
                requests.retain_mut(|row| {
                    row.response = None;
                    !row.absent.is_empty()
                });
                next.markdown = BTreeMap::new();
            }
        }
        return Ok(next);
    }
    if own.is_none() || peer.is_none() {
        return Err(Error::Invalid(
            "REQ route awaits an exact offer and acknowledgement",
        ));
    }
    let (sender, recipient) = match side {
        Side::Sender => (own, peer),
        Side::Recipient => (peer, own),
    };
    if !Lane::handshake_current(sender, recipient, attestation)
        || (side == Side::Recipient && !recipient.is_some_and(|r| r.approved_recipient(approval)))
        || (side == Side::Sender && !sender.is_some_and(|r| r.approved_sender(approval)))
    {
        return Err(Error::Invalid(
            "REQ route awaits a current offer and acknowledgement",
        ));
    }
    match (&mut next.wire, action) {
        (
            Wire::Sender { requests, .. },
            Action::Send {
                name,
                expected_active,
                markdown,
                disclosure,
            },
        ) => {
            permit_markdown(approval, markdown, disclosure)?;
            let revision = Revision::of(markdown.as_bytes());
            let row = match find(requests, name, |r| &r.name) {
                Ok(i) => &mut requests[i],
                Err(i) => {
                    requests.insert(
                        i,
                        Sent {
                            name: name.clone(),
                            active: None,
                            retired: Vec::new(),
                        },
                    );
                    &mut requests[i]
                }
            };
            if row.active.as_ref() == Some(&revision)
                || row.retired.iter().any(|r| r.body == revision)
            {
                return Ok(next);
            }
            if row.active.as_ref() != expected_active {
                return Err(Error::Invalid("REQ body changed before publication"));
            }
            if let Some(body) = row.active.replace(revision) {
                retire(row, body, None);
            }
            next.markdown.insert(name.as_str().into(), markdown.into());
        }
        (
            Wire::Recipient { requests, .. },
            Action::Respond {
                request,
                expected_response,
                markdown,
                disclosure,
            },
        ) => {
            permit_markdown(approval, markdown, disclosure)?;
            let current = progress(sender, recipient, attestation, &request.name);
            let open = current
                .open
                .filter(|r| &r.request == request)
                .ok_or(Error::Invalid(
                    "REQ response targets a stale or different body",
                ))?;
            let hash = Revision::of(markdown.as_bytes());
            if open.response.as_ref().is_some_and(|r| r.revision == hash) {
                return Ok(next);
            }
            if open
                .response
                .as_ref()
                .map(|r| &r.revision)
                .or(open.stale_response.as_ref())
                != expected_response
            {
                return Err(Error::Invalid("REQ receipt changed before publication"));
            }
            let row = received_mut(requests, &request.name);
            if row.absent.contains(&request.body) {
                return Err(Error::Invalid("REQ response targets a pruned body"));
            }
            row.response = Some(Receipt {
                body: request.body.clone(),
                markdown: hash,
            });
            next.markdown
                .insert(request.name.response_name(), markdown.into());
        }
        (Wire::Sender { requests, .. }, Action::Close(intent)) => {
            let request = &intent.request;
            let row = (request.binding == *binding)
                .then(|| find(requests, &request.name, |r| &r.name).ok())
                .flatten()
                .map(|i| &mut requests[i])
                .ok_or(Error::Invalid(
                    "REQ close targets a different route or filename",
                ))?;
            if row
                .retired
                .iter()
                .any(|r| r.body == request.body && r.closed_via == Some(intent.via))
            {
                return Ok(next);
            }
            if row.active.as_ref() != Some(&request.body) {
                return Err(Error::Invalid("REQ close targets a stale body"));
            }
            row.active = None;
            retire(row, request.body.clone(), Some(intent.via));
            next.markdown.remove(request.name.as_str());
        }
        (Wire::Recipient { requests, .. }, Action::RecordAbsence(closure)) => {
            let request = &closure.request;
            if !progress(sender, recipient, attestation, &request.name)
                .closed
                .iter()
                .any(|r| &r.closure == closure)
            {
                return Err(Error::Invalid(
                    "REQ absence requires exact sender close evidence",
                ));
            }
            let row = received_mut(requests, &request.name);
            if let Err(i) = row.absent.binary_search(&request.body) {
                row.absent.insert(i, request.body.clone());
            }
            if row
                .response
                .as_ref()
                .is_some_and(|r| r.body == request.body)
            {
                row.response = None;
                next.markdown.remove(&request.name.response_name());
            }
        }
        _ => {
            return Err(Error::Invalid(
                "REQ operation is not authorized for this writer side",
            ))
        }
    }
    next.validate()?;
    Ok(next)
}

fn permit_markdown(approval: &Approval, markdown: &str, disclosure: Disclosure) -> Result<()> {
    if approval.audience == Audience::ApprovedPublic && disclosure != Disclosure::ExplicitlyPublic {
        return Err(Error::Invalid(
            "REQ Markdown is not approved for public disclosure",
        ));
    }
    markdown_len(markdown.len())
}

/// A live grant can attest once when upgrading a legacy lane. Changing an
/// established posture requires a renewed grant and the withdrawal that scrubs
/// any Markdown published under the prior grant.
fn preserve_attestation(
    consent: uuid::Uuid,
    previous: &Option<Revision>,
    approval: &Approval,
    next: &Revision,
) -> Result<()> {
    if consent == approval.consent && previous.as_ref().is_some_and(|prior| prior != next) {
        return Err(Error::Invalid(
            "REQ visibility attestation changed; withdraw and renew consent",
        ));
    }
    Ok(())
}

fn markdown_len(len: usize) -> Result<()> {
    if len as u64 > MAX_MARKDOWN {
        return Err(Error::Invalid("REQ Markdown exceeds its byte budget"));
    }
    Ok(())
}

fn find<T>(
    rows: &[T],
    name: &ReqName,
    key: impl Fn(&T) -> &ReqName,
) -> std::result::Result<usize, usize> {
    rows.binary_search_by(|row| key(row).cmp(name))
}

fn received_mut<'a>(rows: &'a mut Vec<Received>, name: &ReqName) -> &'a mut Received {
    match find(rows, name, |r| &r.name) {
        Ok(i) => &mut rows[i],
        Err(i) => {
            rows.insert(
                i,
                Received {
                    name: name.clone(),
                    response: None,
                    absent: Vec::new(),
                },
            );
            &mut rows[i]
        }
    }
}

fn retire(row: &mut Sent, body: Revision, closed_via: Option<CloseVia>) {
    let i = row
        .retired
        .binary_search_by(|r| r.body.cmp(&body))
        .expect_err("active is not retired");
    row.retired.insert(i, Retired { body, closed_via });
}
