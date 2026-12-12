//! Bounded row-register replication with deterministic HLC ordering.
//! Use `DurableReplica` for commit-before-ACK; `Replica` alone is an in-memory model.
#![forbid(unsafe_code)]
mod codec;
mod durable;
pub use durable::{DurableError, DurableReplica, SqlReplica};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidConfig,
    ClockOverflow,
    ClockSkew,
    SequenceOverflow,
    WrongDatabase,
    WrongEpoch,
    WrongSchema,
    NotMember,
    InvalidEnvelope,
    InvalidPayload,
    UnsupportedConstraint,
    Integrity,
    Backpressure,
    RejectedFrontier,
    Unstable,
    InvalidSnapshot,
    UnknownRow,
    Quarantined,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Hlc {
    pub physical_ms: u64,
    pub logical: u32,
}
impl Hlc {
    pub const fn new(physical_ms: u64, logical: u32) -> Self {
        Self {
            physical_ms,
            logical,
        }
    }
    pub fn tick(&mut self, now: u64) -> Result<Self, Error> {
        let next = if now > self.physical_ms {
            Self::new(now, 0)
        } else {
            Self::new(
                self.physical_ms,
                self.logical.checked_add(1).ok_or(Error::ClockOverflow)?,
            )
        };
        *self = next;
        Ok(next)
    }
    pub fn observe(&mut self, remote: Self, now: u64, max_future_ms: u64) -> Result<Self, Error> {
        if remote.physical_ms > now.saturating_add(max_future_ms) {
            return Err(Error::ClockSkew);
        }
        let p = self.physical_ms.max(remote.physical_ms).max(now);
        let l = if p == self.physical_ms && p == remote.physical_ms {
            self.logical
                .max(remote.logical)
                .checked_add(1)
                .ok_or(Error::ClockOverflow)?
        } else if p == self.physical_ms {
            self.logical.checked_add(1).ok_or(Error::ClockOverflow)?
        } else if p == remote.physical_ms {
            remote.logical.checked_add(1).ok_or(Error::ClockOverflow)?
        } else {
            0
        };
        *self = Self::new(p, l);
        Ok(*self)
    }
}
/// A nonzero, globally unique incarnation. Clone/restore as an independent writer
/// MUST allocate a new incarnation via a coordinated epoch resnapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Origin(u128);
impl Origin {
    pub fn new(id: u128) -> Result<Self, Error> {
        if id == 0 {
            Err(Error::InvalidConfig)
        } else {
            Ok(Self(id))
        }
    }
    pub fn value(self) -> u128 {
        self.0
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Dot {
    pub origin: Origin,
    pub seq: u64,
}
/// Identity is immutable and globally scoped by birth incarnation/envelope/ordinal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RowId {
    origin: Origin,
    birth_seq: u64,
    ordinal: u32,
}
impl std::fmt::Display for RowId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:032x}:{:016x}:{:08x}",
            self.origin.0, self.birth_seq, self.ordinal
        )
    }
}
impl RowId {
    pub fn origin(self) -> Origin {
        self.origin
    }
    pub fn birth_seq(self) -> u64 {
        self.birth_seq
    }
    pub fn ordinal(self) -> u32 {
        self.ordinal
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stamp {
    pub clock: Hlc,
    pub dot: Dot,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cell {
    Null,
    Integer(i64),
    Text(String),
    Bytes(Vec<u8>),
    Boolean(bool),
}
pub type Payload = Vec<Cell>;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Integer,
    Text,
    Bytes,
    Boolean,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub kind: Kind,
    pub nullable: bool,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Constraints {
    pub arbitrary_primary_key: bool,
    pub secondary_unique: bool,
    pub foreign_key: bool,
    pub cross_row_check: bool,
    pub offline_ddl: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schema {
    pub columns: Vec<Column>,
}
impl Schema {
    pub fn new(columns: Vec<Column>, constraints: Constraints) -> Result<Self, Error> {
        if constraints != Constraints::default() {
            return Err(Error::UnsupportedConstraint);
        }
        let mut names = BTreeSet::new();
        if columns.is_empty()
            || columns.len() > 256
            || columns
                .iter()
                .any(|c| c.name.is_empty() || c.name.len() > 256 || !names.insert(c.name.clone()))
        {
            return Err(Error::InvalidConfig);
        }
        Ok(Self { columns })
    }
    /// Canonical bytes used by the SQL projection; validates this schema first.
    pub fn encode_payload(&self, payload: &Payload, limits: Limits) -> Result<Vec<u8>, Error> {
        self.validate(payload, &limits)?;
        Ok(codec::payload_bytes(payload))
    }
    pub fn decode_payload(&self, bytes: &[u8], limits: Limits) -> Result<Payload, Error> {
        if bytes.len() > limits.max_payload_bytes.saturating_add(256 * 9 + 5) {
            return Err(Error::Backpressure);
        }
        let payload = codec::read_payload(bytes, &limits)?;
        self.validate(&payload, &limits)?;
        Ok(payload)
    }
    /// SHA-256 of the canonical, length-prefixed schema bytes.
    pub fn hash(&self) -> [u8; 32] {
        codec::sha256(&codec::schema_bytes(self))
    }
    fn validate(&self, payload: &Payload, limits: &Limits) -> Result<(), Error> {
        if payload.len() != self.columns.len() {
            return Err(Error::InvalidPayload);
        }
        let mut bytes = 0usize;
        for (value, column) in payload.iter().zip(&self.columns) {
            let valid = match value {
                Cell::Null => column.nullable,
                Cell::Integer(_) => column.kind == Kind::Integer,
                Cell::Text(s) => {
                    bytes = bytes.saturating_add(s.len());
                    column.kind == Kind::Text
                }
                Cell::Bytes(s) => {
                    bytes = bytes.saturating_add(s.len());
                    column.kind == Kind::Bytes
                }
                Cell::Boolean(_) => column.kind == Kind::Boolean,
            };
            if !valid {
                return Err(Error::InvalidPayload);
            }
        }
        if bytes > limits.max_payload_bytes {
            Err(Error::Backpressure)
        } else {
            Ok(())
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowVersion {
    pub id: RowId,
    pub stamp: Stamp,
    pub payload: Option<Payload>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub database: [u8; 16],
    pub epoch: u64,
    pub schema_hash: [u8; 32],
    pub dot: Dot,
    pub clock: Hlc,
    pub rows: Vec<RowVersion>,
}
impl Envelope {
    /// Checksummed canonical transport bytes. Transport authentication and routing
    /// authorization remain the caller's responsibility.
    pub fn encode(&self, limits: Limits) -> Result<Vec<u8>, Error> {
        self.validate_shape(&limits)?;
        if codec::envelope_len(self).saturating_add(40) > limits.max_envelope_bytes {
            return Err(Error::Backpressure);
        }
        let mut out = b"RSQLENV1".to_vec();
        out.extend_from_slice(&codec::envelope_bytes(self));
        out.extend_from_slice(&codec::sha256(&out));
        Ok(out)
    }
    pub fn decode(bytes: &[u8], limits: Limits) -> Result<Self, Error> {
        if bytes.len() < 40 || bytes.len() > limits.max_envelope_bytes || &bytes[..8] != b"RSQLENV1"
        {
            return Err(Error::InvalidEnvelope);
        }
        let (body, checksum) = bytes.split_at(bytes.len() - 32);
        if codec::sha256(body).as_slice() != checksum {
            return Err(Error::Integrity);
        }
        let envelope = codec::read_envelope(&body[8..], &limits)?;
        envelope.validate_shape(&limits)?;
        Ok(envelope)
    }
    fn validate_shape(&self, limits: &Limits) -> Result<(), Error> {
        if self.database == [0; 16]
            || self.epoch == 0
            || self.dot.seq == 0
            || self.rows.is_empty()
            || self.rows.len() > limits.max_envelope_rows
            || self.rows.len() > u32::MAX as usize
        {
            return Err(Error::InvalidEnvelope);
        }
        let mut ids = BTreeSet::new();
        for row in &self.rows {
            if row.id.birth_seq == 0
                || row.stamp.dot != self.dot
                || row.stamp.clock != self.clock
                || !ids.insert(row.id)
            {
                return Err(Error::InvalidEnvelope);
            }
            if let Some(payload) = &row.payload {
                if payload.len() > 256 {
                    return Err(Error::InvalidPayload);
                }
                let bytes = payload.iter().fold(0usize, |n, c| {
                    n.saturating_add(match c {
                        Cell::Text(s) => s.len(),
                        Cell::Bytes(s) => s.len(),
                        _ => 0,
                    })
                });
                if bytes > limits.max_payload_bytes {
                    return Err(Error::Backpressure);
                }
            }
        }
        if codec::envelope_len(self).saturating_add(40) > limits.max_envelope_bytes {
            return Err(Error::Backpressure);
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Insert(Payload),
    Put(RowId, Payload),
    Delete(RowId),
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ack {
    pub epoch: u64,
    pub frontier: BTreeMap<Origin, u64>,
    pub observed: Hlc,
}
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_members: usize,
    pub max_rows: usize,
    pub max_history: usize,
    pub max_gaps: usize,
    pub max_envelope_rows: usize,
    pub max_payload_bytes: usize,
    pub max_envelope_bytes: usize,
    pub max_state_bytes: usize,
    pub max_future_ms: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_members: 64,
            max_rows: 100_000,
            max_history: 4096,
            max_gaps: 1024,
            max_envelope_rows: 1024,
            max_payload_bytes: 1024 * 1024,
            max_envelope_bytes: 4 * 1024 * 1024,
            max_state_bytes: 16 * 1024 * 1024,
            max_future_ms: 300_000,
        }
    }
}
#[derive(Debug, Clone)]
pub struct Replica {
    database: [u8; 16],
    epoch: u64,
    schema: Schema,
    origin: Origin,
    members: BTreeSet<Origin>,
    limits: Limits,
    clock: Hlc,
    rows: BTreeMap<RowId, RowVersion>,
    receipts: BTreeMap<Dot, Envelope>,
    contiguous: BTreeMap<Origin, u64>,
    gaps: BTreeMap<Origin, BTreeSet<u64>>,
    rejection: BTreeMap<Origin, u64>,
    peers: BTreeMap<Origin, Ack>,
    gc_clock: Hlc,
    quarantined: BTreeSet<Origin>,
}
/// Trusted, coordinated epoch handoff. Every member must install this complete cut
/// before sending in the new epoch; transport authentication is the caller's job.
#[derive(Debug, Clone)]
pub struct Resnapshot {
    state: Replica,
}
impl Replica {
    pub fn new(
        database: [u8; 16],
        epoch: u64,
        schema: Schema,
        origin: Origin,
        members: Vec<Origin>,
        limits: Limits,
    ) -> Result<Self, Error> {
        let set: BTreeSet<_> = members.iter().copied().collect();
        if database == [0; 16]
            || epoch == 0
            || set.len() != members.len()
            || set.is_empty()
            || !set.contains(&origin)
            || set.len() > limits.max_members
            || limits.max_rows == 0
            || limits.max_history == 0
            || limits.max_gaps == 0
            || limits.max_envelope_rows == 0
            || limits.max_state_bytes == 0
        {
            return Err(Error::InvalidConfig);
        }
        // Revalidate public schema fields: callers can construct a Schema directly.
        Schema::new(schema.columns.clone(), Constraints::default())?;
        Ok(Self {
            database,
            epoch,
            schema,
            origin,
            members: set.clone(),
            limits,
            clock: Hlc::default(),
            rows: BTreeMap::new(),
            receipts: BTreeMap::new(),
            contiguous: set.iter().map(|o| (*o, 0)).collect(),
            gaps: set.iter().map(|o| (*o, BTreeSet::new())).collect(),
            rejection: set.iter().map(|o| (*o, 0)).collect(),
            peers: BTreeMap::new(),
            gc_clock: Hlc::default(),
            quarantined: BTreeSet::new(),
        })
    }
    pub fn rows(&self) -> &BTreeMap<RowId, RowVersion> {
        &self.rows
    }
    pub fn row(&self, id: RowId) -> Option<&RowVersion> {
        self.rows.get(&id)
    }
    pub fn origin(&self) -> Origin {
        self.origin
    }
    pub fn ack(&self) -> Ack {
        Ack {
            epoch: self.epoch,
            frontier: self.contiguous.clone(),
            observed: self.clock,
        }
    }
    pub fn outbox(&self) -> Vec<Envelope> {
        self.receipts
            .values()
            .filter(|e| e.dot.origin == self.origin)
            .cloned()
            .collect()
    }
    pub fn local(&mut self, changes: Vec<Change>, now: u64) -> Result<Envelope, Error> {
        if self.quarantined.contains(&self.origin) {
            return Err(Error::Quarantined);
        }
        if changes.is_empty() || changes.len() > self.limits.max_envelope_rows {
            return Err(Error::InvalidEnvelope);
        }
        let mut next = self.clone();
        let seq = next.contiguous[&next.origin]
            .checked_add(1)
            .ok_or(Error::SequenceOverflow)?;
        let dot = Dot {
            origin: next.origin,
            seq,
        };
        let clock = next.clock.tick(now)?;
        let stamp = Stamp { clock, dot };
        let mut rows = BTreeMap::new();
        for (i, change) in changes.into_iter().enumerate() {
            let (id, payload) = match change {
                Change::Insert(p) => (
                    RowId {
                        origin: next.origin,
                        birth_seq: seq,
                        ordinal: u32::try_from(i).map_err(|_| Error::InvalidEnvelope)?,
                    },
                    Some(p),
                ),
                Change::Put(id, p) => {
                    if !next.rows.contains_key(&id) {
                        return Err(Error::UnknownRow);
                    }
                    (id, Some(p))
                }
                Change::Delete(id) => {
                    if !next.rows.contains_key(&id) {
                        return Err(Error::UnknownRow);
                    }
                    (id, None)
                }
            };
            if let Some(p) = &payload {
                next.schema.validate(p, &next.limits)?;
            }
            rows.insert(id, RowVersion { id, stamp, payload });
        }
        let envelope = Envelope {
            database: next.database,
            epoch: next.epoch,
            schema_hash: next.schema.hash(),
            dot,
            clock,
            rows: rows.into_values().collect(),
        };
        next.install(&envelope)?;
        next.encode()?; // enforce aggregate bound before publishing any state
        *self = next;
        Ok(envelope)
    }
    pub fn receive(&mut self, envelope: &Envelope, now: u64) -> Result<Ack, Error> {
        let outcome = self.receive_inner(envelope, now);
        if matches!(outcome, Err(Error::Integrity | Error::ClockSkew))
            && envelope.database == self.database
            && envelope.epoch == self.epoch
            && self.members.contains(&envelope.dot.origin)
        {
            let mut next = self.clone();
            next.quarantined.insert(envelope.dot.origin);
            next.encode()?;
            *self = next;
        }
        outcome
    }
    fn receive_inner(&mut self, envelope: &Envelope, now: u64) -> Result<Ack, Error> {
        if self.quarantined.contains(&envelope.dot.origin) {
            return Err(Error::Quarantined);
        }
        self.validate_route(envelope)?;
        // Compare the complete previously accepted dot before payload validation:
        // equivocation is still equivocation when the replacement is malformed.
        if let Some(previous) = self.receipts.get(&envelope.dot) {
            if previous != envelope {
                return Err(Error::Integrity);
            }
            return Ok(self.ack());
        }
        self.validate(envelope)?;
        if envelope.dot.seq <= self.rejection[&envelope.dot.origin] {
            return Err(Error::RejectedFrontier);
        }
        if envelope.clock <= self.gc_clock {
            return Err(Error::RejectedFrontier);
        }
        let mut next = self.clone();
        next.clock
            .observe(envelope.clock, now, next.limits.max_future_ms)?;
        next.install(envelope)?;
        next.encode()?;
        *self = next;
        Ok(self.ack())
    }
    fn validate_route(&self, e: &Envelope) -> Result<(), Error> {
        if e.database != self.database {
            return Err(Error::WrongDatabase);
        }
        if e.epoch != self.epoch {
            return Err(Error::WrongEpoch);
        }
        if e.schema_hash != self.schema.hash() {
            return Err(Error::WrongSchema);
        }
        if !self.members.contains(&e.dot.origin) {
            return Err(Error::NotMember);
        }
        Ok(())
    }
    fn validate(&self, e: &Envelope) -> Result<(), Error> {
        self.validate_route(e)?;
        e.validate_shape(&self.limits)?;
        if e.dot.seq == 0 || e.rows.is_empty() || e.rows.len() > self.limits.max_envelope_rows {
            return Err(Error::InvalidEnvelope);
        }
        let mut ids = BTreeSet::new();
        for row in &e.rows {
            if row.id.birth_seq == 0
                || row.stamp.dot != e.dot
                || row.stamp.clock != e.clock
                || !ids.insert(row.id)
            {
                return Err(Error::InvalidEnvelope);
            }
            if let Some(p) = &row.payload {
                self.schema.validate(p, &self.limits)?;
            }
            if let Some(existing) = self.rows.get(&row.id) {
                if existing.stamp == row.stamp && existing.payload != row.payload {
                    return Err(Error::Integrity);
                }
            }
        }
        if codec::envelope_len(e).saturating_add(40) > self.limits.max_envelope_bytes {
            return Err(Error::Backpressure);
        }
        Ok(())
    }
    fn install(&mut self, e: &Envelope) -> Result<(), Error> {
        self.validate(e)?;
        if self.receipts.len() >= self.limits.max_history {
            return Err(Error::Backpressure);
        }
        for row in &e.rows {
            if self
                .rows
                .get(&row.id)
                .is_none_or(|old| old.stamp < row.stamp)
            {
                self.rows.insert(row.id, row.clone());
            }
        }
        if self.rows.len() > self.limits.max_rows {
            return Err(Error::Backpressure);
        }
        let frontier = self
            .contiguous
            .get_mut(&e.dot.origin)
            .ok_or(Error::NotMember)?;
        let gaps = self.gaps.get_mut(&e.dot.origin).ok_or(Error::NotMember)?;
        if e.dot.seq > *frontier {
            gaps.insert(e.dot.seq);
        }
        while let Some(next) = frontier.checked_add(1) {
            if !gaps.remove(&next) {
                break;
            }
            *frontier = next;
        }
        if self.gaps.values().map(BTreeSet::len).sum::<usize>() > self.limits.max_gaps {
            return Err(Error::Backpressure);
        }
        self.receipts.insert(e.dot, e.clone());
        Ok(())
    }
    /// Record an authenticated peer's durable ACK. This must come from that peer;
    /// synthesized delivery estimates are not valid GC evidence.
    pub fn record_ack(&mut self, peer: Origin, ack: Ack) -> Result<(), Error> {
        if peer == self.origin || !self.members.contains(&peer) {
            return Err(Error::NotMember);
        }
        if self.quarantined.contains(&peer) {
            return Err(Error::Quarantined);
        }
        if ack.epoch != self.epoch {
            return Err(Error::WrongEpoch);
        }
        if ack.frontier.len() != self.members.len()
            || ack.frontier.keys().any(|o| !self.members.contains(o))
        {
            return Err(Error::InvalidEnvelope);
        }
        if let Some(old) = self.peers.get(&peer) {
            if ack.observed < old.observed || old.frontier.iter().any(|(o, n)| ack.frontier[o] < *n)
            {
                return Err(Error::InvalidEnvelope);
            }
        }
        let mut next = self.clone();
        next.peers.insert(peer, ack);
        next.encode()?;
        *self = next;
        Ok(())
    }
    /// Barrier GC: every member must durably cover every origin's advertised own
    /// contiguous cut. Their observed clocks establish a floor for future events.
    /// A time-to-live is never sufficient evidence for collection.
    pub fn collect_stable(&mut self) -> Result<usize, Error> {
        if self
            .quarantined
            .iter()
            .any(|origin| self.members.contains(origin))
        {
            return Err(Error::Quarantined);
        }
        let own = self.ack();
        let acks: Vec<_> = self
            .members
            .iter()
            .map(|o| {
                if *o == self.origin {
                    Ok(&own)
                } else {
                    self.peers.get(o).ok_or(Error::Unstable)
                }
            })
            .collect::<Result<_, _>>()?;
        let mut cut = BTreeMap::new();
        for origin in &self.members {
            let origin_ack = if *origin == self.origin {
                &own
            } else {
                self.peers.get(origin).ok_or(Error::Unstable)?
            };
            let seq = origin_ack.frontier[origin];
            if acks.iter().any(|a| a.frontier[origin] < seq) {
                return Err(Error::Unstable);
            }
            cut.insert(*origin, seq);
        }
        let floor = acks
            .iter()
            .map(|a| a.observed)
            .min()
            .ok_or(Error::Unstable)?;
        let mut next = self.clone();
        next.gc_clock = next.gc_clock.max(floor);
        for (origin, seq) in &cut {
            next.rejection
                .insert(*origin, (*seq).max(next.rejection[origin]));
        }
        let before = next.rows.len();
        next.rows.retain(|_, r| {
            !(r.payload.is_none()
                && r.stamp.clock <= floor
                && cut
                    .get(&r.stamp.dot.origin)
                    .is_some_and(|seq| r.stamp.dot.seq <= *seq))
        });
        next.receipts.retain(|dot, _| dot.seq > cut[&dot.origin]);
        next.encode()?;
        let count = before - next.rows.len();
        *self = next;
        Ok(count)
    }
    /// Coordinated membership change. All new incarnation IDs must be disjoint
    /// from the previous membership; old-epoch history is permanently rejected.
    pub fn reconfigure(
        &self,
        new_epoch: u64,
        new_origin: Origin,
        members: Vec<Origin>,
    ) -> Result<Resnapshot, Error> {
        if new_epoch <= self.epoch || members.iter().any(|o| self.members.contains(o)) {
            return Err(Error::WrongEpoch);
        }
        let mut state = Self::new(
            self.database,
            new_epoch,
            self.schema.clone(),
            new_origin,
            members,
            self.limits,
        )?;
        state.clock = self.clock;
        state.gc_clock = self.gc_clock;
        state.rows = self.rows.clone();
        state.encode()?;
        Ok(Resnapshot { state })
    }
    pub fn resnapshot(
        snapshot: &Resnapshot,
        origin: Origin,
        limits: Limits,
    ) -> Result<Self, Error> {
        if !snapshot.state.members.contains(&origin) {
            return Err(Error::NotMember);
        }
        let mut state = snapshot.state.clone();
        state.origin = origin;
        state.limits = limits;
        state.encode()?;
        Ok(state)
    }
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        if self.members.len() > self.limits.max_members
            || self.rows.len() > self.limits.max_rows
            || self.receipts.len() > self.limits.max_history
            || self.gaps.values().map(BTreeSet::len).sum::<usize>() > self.limits.max_gaps
            || codec::state_len(self) > self.limits.max_state_bytes
        {
            return Err(Error::Backpressure);
        }
        for row in self.rows.values() {
            if let Some(payload) = &row.payload {
                self.schema.validate(payload, &self.limits)?;
            }
        }
        for envelope in self.receipts.values() {
            envelope.validate_shape(&self.limits)?;
        }
        Ok(codec::encode(self))
    }
    pub fn decode(bytes: &[u8], limits: Limits) -> Result<Self, Error> {
        codec::decode(bytes, limits)
    }
}
