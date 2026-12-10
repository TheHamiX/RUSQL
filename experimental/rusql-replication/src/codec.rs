use super::*;
fn u32out(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&(n as u32).to_be_bytes());
}
fn bytesout(out: &mut Vec<u8>, bytes: &[u8]) {
    u32out(out, bytes.len());
    out.extend_from_slice(bytes);
}
fn clockout(out: &mut Vec<u8>, h: Hlc) {
    out.extend_from_slice(&h.physical_ms.to_be_bytes());
    out.extend_from_slice(&h.logical.to_be_bytes());
}
fn originout(out: &mut Vec<u8>, o: Origin) {
    out.extend_from_slice(&o.0.to_be_bytes());
}
fn dotout(out: &mut Vec<u8>, d: Dot) {
    originout(out, d.origin);
    out.extend_from_slice(&d.seq.to_be_bytes());
}
fn rowout(out: &mut Vec<u8>, r: &RowVersion) {
    originout(out, r.id.origin);
    out.extend_from_slice(&r.id.birth_seq.to_be_bytes());
    out.extend_from_slice(&r.id.ordinal.to_be_bytes());
    clockout(out, r.stamp.clock);
    dotout(out, r.stamp.dot);
    payloadout(out, r.payload.as_ref());
}
fn payloadout(out: &mut Vec<u8>, payload: Option<&Payload>) {
    if let Some(payload) = payload {
        out.push(1);
        u32out(out, payload.len());
        for cell in payload {
            match cell {
                Cell::Null => out.push(0),
                Cell::Integer(n) => {
                    out.push(1);
                    out.extend_from_slice(&n.to_be_bytes());
                }
                Cell::Text(s) => {
                    out.push(2);
                    bytesout(out, s.as_bytes());
                }
                Cell::Bytes(s) => {
                    out.push(3);
                    bytesout(out, s);
                }
                Cell::Boolean(b) => {
                    out.push(4);
                    out.push(u8::from(*b));
                }
            }
        }
    } else {
        out.push(0);
    }
}
/// Exact encoded size without allocating an additional copy of caller data.
pub fn payload_len(payload: Option<&Payload>) -> usize {
    let Some(payload) = payload else {
        return 1;
    };
    payload.iter().fold(5usize, |n, cell| {
        n.saturating_add(match cell {
            Cell::Null => 1,
            Cell::Integer(_) => 9,
            Cell::Boolean(_) => 2,
            Cell::Text(s) => 5usize.saturating_add(s.len()),
            Cell::Bytes(s) => 5usize.saturating_add(s.len()),
        })
    })
}
pub fn envelope_len(e: &Envelope) -> usize {
    e.rows.iter().fold(96usize, |n, r| {
        n.saturating_add(64)
            .saturating_add(payload_len(r.payload.as_ref()))
    })
}

pub fn schema_bytes(s: &Schema) -> Vec<u8> {
    let mut out = b"RSQLSCHEMA1".to_vec();
    u32out(&mut out, s.columns.len());
    for c in &s.columns {
        bytesout(&mut out, c.name.as_bytes());
        out.push(match c.kind {
            Kind::Integer => 0,
            Kind::Text => 1,
            Kind::Bytes => 2,
            Kind::Boolean => 3,
        });
        out.push(u8::from(c.nullable));
    }
    out
}
pub fn envelope_bytes(e: &Envelope) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&e.database);
    out.extend_from_slice(&e.epoch.to_be_bytes());
    out.extend_from_slice(&e.schema_hash);
    dotout(&mut out, e.dot);
    clockout(&mut out, e.clock);
    u32out(&mut out, e.rows.len());
    for r in &e.rows {
        rowout(&mut out, r);
    }
    out
}
fn frontierout(out: &mut Vec<u8>, f: &BTreeMap<Origin, u64>) {
    u32out(out, f.len());
    for (o, s) in f {
        originout(out, *o);
        out.extend_from_slice(&s.to_be_bytes());
    }
}
pub fn state_len(s: &Replica) -> usize {
    let mut n = 8usize
        + 16
        + 8
        + 4
        + schema_bytes(&s.schema).len()
        + 16
        + 4
        + 12
        + 12
        + 4
        + 4
        + 4
        + 4
        + 4
        + 4
        + 4
        + 32;
    n = n.saturating_add(s.members.len().saturating_mul(16));
    for row in s.rows.values() {
        n = n
            .saturating_add(64)
            .saturating_add(payload_len(row.payload.as_ref()));
    }
    for envelope in s.receipts.values() {
        n = n.saturating_add(4).saturating_add(envelope_len(envelope));
    }
    n = n.saturating_add((s.contiguous.len().saturating_add(s.rejection.len())).saturating_mul(24));
    for gaps in s.gaps.values() {
        n = n
            .saturating_add(20)
            .saturating_add(gaps.len().saturating_mul(8));
    }
    n = n.saturating_add(s.quarantined.len().saturating_mul(16));
    for ack in s.peers.values() {
        n = n
            .saturating_add(40)
            .saturating_add(ack.frontier.len().saturating_mul(24));
    }
    n
}
pub fn encode(s: &Replica) -> Vec<u8> {
    let mut out = b"RSQLREP1".to_vec();
    out.extend_from_slice(&s.database);
    out.extend_from_slice(&s.epoch.to_be_bytes());
    bytesout(&mut out, &schema_bytes(&s.schema));
    originout(&mut out, s.origin);
    u32out(&mut out, s.members.len());
    for o in &s.members {
        originout(&mut out, *o);
    }
    clockout(&mut out, s.clock);
    clockout(&mut out, s.gc_clock);
    u32out(&mut out, s.rows.len());
    for r in s.rows.values() {
        rowout(&mut out, r);
    }
    u32out(&mut out, s.receipts.len());
    for e in s.receipts.values() {
        bytesout(&mut out, &envelope_bytes(e));
    }
    frontierout(&mut out, &s.contiguous);
    frontierout(&mut out, &s.rejection);
    u32out(&mut out, s.gaps.len());
    for (o, gaps) in &s.gaps {
        originout(&mut out, *o);
        u32out(&mut out, gaps.len());
        for n in gaps {
            out.extend_from_slice(&n.to_be_bytes());
        }
    }
    u32out(&mut out, s.quarantined.len());
    for o in &s.quarantined {
        originout(&mut out, *o);
    }
    u32out(&mut out, s.peers.len());
    for (o, a) in &s.peers {
        originout(&mut out, *o);
        out.extend_from_slice(&a.epoch.to_be_bytes());
        frontierout(&mut out, &a.frontier);
        clockout(&mut out, a.observed);
    }
    let checksum = sha256(&out);
    out.extend_from_slice(&checksum);
    out
}
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.pos.checked_add(n).ok_or(Error::InvalidSnapshot)?;
        let bytes = self
            .bytes
            .get(self.pos..end)
            .ok_or(Error::InvalidSnapshot)?;
        self.pos = end;
        Ok(bytes)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        self.take(N)?.try_into().map_err(|_| Error::InvalidSnapshot)
    }
    fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }
    fn boolean(&mut self) -> Result<bool, Error> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::InvalidSnapshot),
        }
    }
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(self.array()?))
    }
    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_be_bytes(self.array()?))
    }
    fn count(&mut self, max: usize) -> Result<usize, Error> {
        let n = self.u32()? as usize;
        if n > max || n > self.bytes.len().saturating_sub(self.pos) {
            Err(Error::InvalidSnapshot)
        } else {
            Ok(n)
        }
    }
    fn bytes(&mut self, max: usize) -> Result<&'a [u8], Error> {
        let n = self.count(max)?;
        self.take(n)
    }
    fn string(&mut self, max: usize) -> Result<String, Error> {
        String::from_utf8(self.bytes(max)?.to_vec()).map_err(|_| Error::InvalidSnapshot)
    }
    fn origin(&mut self) -> Result<Origin, Error> {
        Origin::new(u128::from_be_bytes(self.array()?)).map_err(|_| Error::InvalidSnapshot)
    }
    fn clock(&mut self) -> Result<Hlc, Error> {
        Ok(Hlc::new(self.u64()?, self.u32()?))
    }
    fn dot(&mut self) -> Result<Dot, Error> {
        let d = Dot {
            origin: self.origin()?,
            seq: self.u64()?,
        };
        if d.seq == 0 {
            Err(Error::InvalidSnapshot)
        } else {
            Ok(d)
        }
    }
    fn row(&mut self, limits: &Limits) -> Result<RowVersion, Error> {
        let id = RowId {
            origin: self.origin()?,
            birth_seq: self.u64()?,
            ordinal: self.u32()?,
        };
        if id.birth_seq == 0 {
            return Err(Error::InvalidSnapshot);
        }
        let stamp = Stamp {
            clock: self.clock()?,
            dot: self.dot()?,
        };
        let payload = self.payload(limits)?;
        Ok(RowVersion { id, stamp, payload })
    }
    fn payload(&mut self, limits: &Limits) -> Result<Option<Payload>, Error> {
        Ok(if self.boolean()? {
            let n = self.count(256)?;
            let mut p = Vec::with_capacity(n);
            for _ in 0..n {
                p.push(match self.byte()? {
                    0 => Cell::Null,
                    1 => Cell::Integer(i64::from_be_bytes(self.array()?)),
                    2 => Cell::Text(self.string(limits.max_payload_bytes)?),
                    3 => Cell::Bytes(self.bytes(limits.max_payload_bytes)?.to_vec()),
                    4 => Cell::Boolean(self.boolean()?),
                    _ => return Err(Error::InvalidSnapshot),
                });
            }
            Some(p)
        } else {
            None
        })
    }
    fn frontier(&mut self, max: usize) -> Result<BTreeMap<Origin, u64>, Error> {
        let n = self.count(max)?;
        let mut f = BTreeMap::new();
        for _ in 0..n {
            if f.insert(self.origin()?, self.u64()?).is_some() {
                return Err(Error::InvalidSnapshot);
            }
        }
        Ok(f)
    }
    fn finished(&self) -> bool {
        self.pos == self.bytes.len()
    }
}
fn read_schema(bytes: &[u8]) -> Result<Schema, Error> {
    let mut r = Reader { bytes, pos: 0 };
    if r.take(11)? != b"RSQLSCHEMA1" {
        return Err(Error::InvalidSnapshot);
    }
    let n = r.count(256)?;
    let mut columns = Vec::with_capacity(n);
    for _ in 0..n {
        columns.push(Column {
            name: r.string(256)?,
            kind: match r.byte()? {
                0 => Kind::Integer,
                1 => Kind::Text,
                2 => Kind::Bytes,
                3 => Kind::Boolean,
                _ => return Err(Error::InvalidSnapshot),
            },
            nullable: r.boolean()?,
        });
    }
    if !r.finished() {
        return Err(Error::InvalidSnapshot);
    }
    Schema::new(columns, Constraints::default())
}
pub fn read_envelope(bytes: &[u8], limits: &Limits) -> Result<Envelope, Error> {
    let mut r = Reader { bytes, pos: 0 };
    let database = r.array()?;
    let epoch = r.u64()?;
    let schema_hash = r.array()?;
    let dot = r.dot()?;
    let clock = r.clock()?;
    let n = r.count(limits.max_envelope_rows)?;
    let mut rows = Vec::with_capacity(n);
    for _ in 0..n {
        rows.push(r.row(limits)?);
    }
    if !r.finished() {
        return Err(Error::InvalidSnapshot);
    }
    Ok(Envelope {
        database,
        epoch,
        schema_hash,
        dot,
        clock,
        rows,
    })
}
pub fn decode(bytes: &[u8], limits: Limits) -> Result<Replica, Error> {
    if bytes.len() > limits.max_state_bytes || bytes.len() < 32 {
        return Err(Error::InvalidSnapshot);
    }
    let (body, digest) = bytes.split_at(bytes.len() - 32);
    if sha256(body).as_slice() != digest {
        return Err(Error::InvalidSnapshot);
    }
    let mut r = Reader {
        bytes: body,
        pos: 0,
    };
    if r.take(8)? != b"RSQLREP1" {
        return Err(Error::InvalidSnapshot);
    }
    let database = r.array()?;
    let epoch = r.u64()?;
    let schema = read_schema(r.bytes(128 * 1024)?)?;
    let origin = r.origin()?;
    let n = r.count(limits.max_members)?;
    let mut members = Vec::with_capacity(n);
    for _ in 0..n {
        members.push(r.origin()?);
    }
    let mut state = Replica::new(database, epoch, schema, origin, members, limits)?;
    state.clock = r.clock()?;
    state.gc_clock = r.clock()?;
    let n = r.count(limits.max_rows)?;
    for _ in 0..n {
        let row = r.row(&limits)?;
        if let Some(p) = &row.payload {
            state.schema.validate(p, &limits)?;
        }
        if row.stamp.clock > state.clock || state.rows.insert(row.id, row).is_some() {
            return Err(Error::InvalidSnapshot);
        }
    }
    let n = r.count(limits.max_history)?;
    for _ in 0..n {
        let e = read_envelope(r.bytes(limits.max_envelope_bytes)?, &limits)?;
        state.validate(&e)?;
        if state.receipts.insert(e.dot, e).is_some() {
            return Err(Error::InvalidSnapshot);
        }
    }
    state.contiguous = r.frontier(limits.max_members)?;
    state.rejection = r.frontier(limits.max_members)?;
    let n = r.count(limits.max_members)?;
    state.gaps.clear();
    let mut total = 0usize;
    for _ in 0..n {
        let origin = r.origin()?;
        let count = r.count(limits.max_gaps)?;
        total = total.saturating_add(count);
        if total > limits.max_gaps {
            return Err(Error::InvalidSnapshot);
        }
        let mut gaps = BTreeSet::new();
        for _ in 0..count {
            if !gaps.insert(r.u64()?) {
                return Err(Error::InvalidSnapshot);
            }
        }
        if state.gaps.insert(origin, gaps).is_some() {
            return Err(Error::InvalidSnapshot);
        }
    }
    let n = r.count(limits.max_members)?;
    for _ in 0..n {
        let o = r.origin()?;
        if !state.members.contains(&o) || !state.quarantined.insert(o) {
            return Err(Error::InvalidSnapshot);
        }
    }
    let n = r.count(limits.max_members)?;
    for _ in 0..n {
        let peer = r.origin()?;
        let epoch = r.u64()?;
        let frontier = r.frontier(limits.max_members)?;
        let observed = r.clock()?;
        state.record_ack(
            peer,
            Ack {
                epoch,
                frontier,
                observed,
            },
        )?;
    }
    if !r.finished() || state.gc_clock > state.clock {
        return Err(Error::InvalidSnapshot);
    }
    let keys: BTreeSet<_> = state.members.clone();
    if state.contiguous.keys().copied().collect::<BTreeSet<_>>() != keys
        || state.rejection.keys().copied().collect::<BTreeSet<_>>() != keys
        || state.gaps.keys().copied().collect::<BTreeSet<_>>() != keys
    {
        return Err(Error::InvalidSnapshot);
    }
    for o in &state.members {
        let low = state.rejection[o];
        let high = state.contiguous[o];
        if low > high || high - low > limits.max_history as u64 {
            return Err(Error::InvalidSnapshot);
        }
        for n in low
            .checked_add(1)
            .into_iter()
            .flat_map(|start| start..=high)
        {
            if !state.receipts.contains_key(&Dot { origin: *o, seq: n }) {
                return Err(Error::InvalidSnapshot);
            }
        }
        let pending: BTreeSet<_> = state
            .receipts
            .keys()
            .filter(|d| d.origin == *o && d.seq > high)
            .map(|d| d.seq)
            .collect();
        if pending != state.gaps[o] || state.gaps[o].first() == high.checked_add(1).as_ref() {
            return Err(Error::InvalidSnapshot);
        }
    }
    if state
        .receipts
        .iter()
        .any(|(d, e)| d.seq <= state.rejection[&d.origin] || e.clock > state.clock)
    {
        return Err(Error::InvalidSnapshot);
    }
    Ok(state)
}

// FIPS 180-4 SHA-256, used for deterministic schema identity and accidental
// corruption detection. This is not a MAC or an authenticated transport.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h = [
        0x6a09e667u32,
        0xbb67ae85,
        0x3c6ef372,
        0xa54ff53a,
        0x510e527f,
        0x9b05688c,
        0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut data = bytes.to_vec();
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in data.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, b) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*b);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(v);
        }
    }
    let mut out = [0u8; 32];
    for (chunk, v) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        chunk.copy_from_slice(&v.to_be_bytes());
    }
    out
}
pub fn payload_bytes(payload: &Payload) -> Vec<u8> {
    let mut bytes = Vec::new();
    payloadout(&mut bytes, Some(payload));
    bytes
}
pub fn read_payload(bytes: &[u8], limits: &Limits) -> Result<Payload, Error> {
    let mut reader = Reader { bytes, pos: 0 };
    let payload = reader.payload(limits)?.ok_or(Error::InvalidPayload)?;
    if !reader.finished() {
        return Err(Error::InvalidPayload);
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encoded_state_size_is_exact() {
        let origin = Origin::new(1).unwrap();
        let schema = Schema::new(
            vec![Column {
                name: "x".into(),
                kind: Kind::Text,
                nullable: true,
            }],
            Constraints::default(),
        )
        .unwrap();
        let mut state =
            Replica::new([1; 16], 1, schema, origin, vec![origin], Limits::default()).unwrap();
        assert_eq!(state_len(&state), encode(&state).len());
        state
            .local(vec![Change::Insert(vec![Cell::Text("value".into())])], 1)
            .unwrap();
        assert_eq!(state_len(&state), encode(&state).len());
    }
    #[test]
    fn known_sha256_vectors() {
        let hex = |b: [u8; 32]| b.iter().map(|v| format!("{v:02x}")).collect::<String>();
        assert_eq!(
            hex(sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
