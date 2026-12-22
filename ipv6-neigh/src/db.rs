use std::borrow::Cow;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hickory_proto::op::{
    Message, MessageType, OpCode, Query, ResponseCode, UpdateMessage, update_message,
};
use hickory_proto::rr::rdata::PTR as PtrRData;
use hickory_proto::rr::{Name, RData, Record, RecordSet, RecordType, TSigner};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::filter::if_ipv6_in_private_subnet;

const TCP_TIMEOUT: Duration = Duration::from_secs(5);
const AXFR_TIMEOUT: Duration = Duration::from_secs(10);
/// Shorter deadlines for loopback DNS servers bound how long the single-threaded
/// main loop can stall on a stuck local hickory-dns.
const LOOPBACK_TCP_TIMEOUT: Duration = Duration::from_secs(1);
const LOOPBACK_AXFR_TIMEOUT: Duration = Duration::from_secs(1);
/// Maximum number of response messages accepted in one AXFR transfer.
const AXFR_MAX_MESSAGES: usize = 1024;
/// Maximum number of answer records accepted across one AXFR transfer.
const AXFR_MAX_ANSWERS: usize = 16_384;
/// Maximum cumulative response message bytes accepted for one AXFR transfer,
/// excluding the two-byte TCP length prefix of each frame.
const AXFR_MAX_WIRE_BYTES: usize = 4 * 1024 * 1024;

fn check_response(response: &Message) -> Result<(), Box<dyn std::error::Error>> {
    let code = response.metadata.response_code;
    if code == ResponseCode::NoError {
        Ok(())
    } else {
        Err(format!("DNS server returned {code:?}").into())
    }
}

/// Whether a DNS server address is local, including IPv4-mapped IPv6.
fn is_loopback(addr: IpAddr) -> bool {
    addr.to_canonical().is_loopback()
}

/// Reject response metadata that does not match the request before trusting its
/// response code.
fn validate_response_header(
    response: &Message,
    request_id: u16,
    request_op_code: OpCode,
) -> Result<(), Box<dyn std::error::Error>> {
    if response.metadata.message_type != MessageType::Response {
        return Err(format!(
            "DNS response has unexpected message type {:?}",
            response.metadata.message_type
        )
        .into());
    }
    if response.metadata.op_code != request_op_code {
        return Err(format!(
            "DNS response opcode mismatch: expected {request_op_code:?}, got {:?}",
            response.metadata.op_code
        )
        .into());
    }
    if response.metadata.id != request_id {
        return Err(format!(
            "DNS response ID mismatch: expected {request_id}, got {}",
            response.metadata.id
        )
        .into());
    }
    if response.metadata.truncation {
        return Err("DNS response is truncated (TC set)".into());
    }
    Ok(())
}

/// Build an RFC 2136 UPDATE that unconditionally adds one record value to an
/// RRset, creating the RRset when it does not already exist.
fn append_record_update(
    name: Name,
    rtype: RecordType,
    rdata: RData,
    ttl: u32,
    zone: &Name,
) -> Message {
    let mut rrset = RecordSet::with_ttl(name, rtype, ttl);
    rrset.add_rdata(rdata);
    update_message::append(rrset, zone.clone(), false, false)
}

/// Build one RFC 2136 UPDATE that deletes the PTR RRset and then adds `target`.
///
/// The delete update precedes the add update inside the same message, so a
/// server processing updates in order replaces the existing PTR target.
fn ptr_upsert_update(ptr_name: Name, rev_zone: Name, target: Name, ttl: u32) -> Message {
    let delete_record = Record::update0(ptr_name.clone(), 0, RecordType::PTR);
    let mut message = update_message::delete_rrset(delete_record, rev_zone, false);
    let add_record = Record::from_rdata(ptr_name, ttl, RData::PTR(PtrRData(target)));
    message.add_update(add_record);
    message
}

/// Read one length-prefixed DNS-over-TCP message.
///
/// Returns the raw message bytes (without the two-byte length prefix) and the
/// parsed message. A zero-length frame is rejected: every DNS message needs at
/// least a header.
async fn read_tcp_message<R>(
    reader: &mut R,
) -> Result<(Vec<u8>, Message), Box<dyn std::error::Error>>
where
    R: AsyncRead + Unpin,
{
    let len: usize = usize::from(reader.read_u16().await?);
    if len == 0 {
        return Err("DNS-over-TCP peer sent a zero-length message".into());
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let message = Message::from_vec(&buf)?;
    Ok((buf, message))
}

/// Whether `record` is an SOA owned by the zone apex.
///
/// Owner and zone are compared ignoring the FQDN flag, because wire-decoded
/// records always carry an absolute name (`lan.`) while the zone may be
/// configured without a trailing dot (`lan`).
fn is_apex_soa(record: &Record, zone: &Name) -> bool {
    record.name.eq_ignore_root(zone) && matches!(&record.data, RData::SOA(_))
}

/// State machine that validates AXFR response framing while collecting A/AAAA records.
struct AxfrCollector<'a> {
    zone: Cow<'a, Name>,
    request_id: u16,
    opening_soa: Option<RData>,
    records: Vec<(String, IpAddr)>,
    message_count: usize,
    answer_count: usize,
    wire_bytes: usize,
    complete: bool,
}

impl<'a> AxfrCollector<'a> {
    fn new(zone: Cow<'a, Name>, request_id: u16) -> Self {
        Self {
            zone,
            request_id,
            opening_soa: None,
            records: Vec::new(),
            message_count: 0,
            answer_count: 0,
            wire_bytes: 0,
            complete: false,
        }
    }

    fn is_complete(&self) -> bool {
        self.complete
    }

    /// Validate and consume one verified AXFR response message.
    fn push_response(
        &mut self,
        response: Message,
        wire_len: usize,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if self.complete {
            return Err("AXFR response received after the closing SOA".into());
        }

        let Some(message_count) = self.message_count.checked_add(1) else {
            return Err("AXFR message count overflow".into());
        };
        if message_count > AXFR_MAX_MESSAGES {
            return Err(format!("AXFR exceeded {AXFR_MAX_MESSAGES} messages").into());
        }
        let Some(answer_count) = self.answer_count.checked_add(response.answers.len()) else {
            return Err("AXFR answer count overflow".into());
        };
        if answer_count > AXFR_MAX_ANSWERS {
            return Err(format!("AXFR exceeded {AXFR_MAX_ANSWERS} answers").into());
        }
        let Some(wire_bytes) = self.wire_bytes.checked_add(wire_len) else {
            return Err("AXFR wire byte count overflow".into());
        };
        if wire_bytes > AXFR_MAX_WIRE_BYTES {
            return Err(format!("AXFR exceeded {AXFR_MAX_WIRE_BYTES} wire bytes").into());
        }

        validate_response_header(&response, self.request_id, OpCode::Query)?;
        if response.metadata.response_code != ResponseCode::NoError {
            return Err(format!("AXFR error: {:?}", response.metadata.response_code).into());
        }
        let answer_len = response.answers.len();
        if answer_len == 0 {
            return Err("AXFR response contained no answers".into());
        }

        self.message_count = message_count;
        self.answer_count = answer_count;
        self.wire_bytes = wire_bytes;

        for (index, record) in response.answers.into_iter().enumerate() {
            let is_last = (index + 1) == answer_len;
            if self.opening_soa.is_none() {
                if !is_apex_soa(&record, &self.zone) {
                    return Err(format!(
                        "AXFR first answer {} is not the zone apex SOA",
                        record.name
                    )
                    .into());
                }
                self.opening_soa = Some(record.data);
                continue;
            }

            if matches!(&record.data, RData::SOA(_)) {
                if !is_apex_soa(&record, &self.zone) {
                    return Err(
                        format!("AXFR SOA answer {} is not at the zone apex", record.name).into(),
                    );
                }
                if Some(&record.data) != self.opening_soa.as_ref() {
                    return Err("AXFR closing SOA does not match the opening SOA".into());
                }
                if !is_last {
                    return Err("AXFR closing SOA must be the final answer of its message".into());
                }
                self.complete = true;
                continue;
            }

            match record.data {
                RData::A(a) => {
                    if let Some(hostname) = extract_hostname(&record.name, &self.zone) {
                        self.records.push((hostname, IpAddr::V4(a.0)));
                    }
                }
                RData::AAAA(aaaa) => {
                    if let Some(hostname) = extract_hostname(&record.name, &self.zone) {
                        self.records.push((hostname, IpAddr::V6(aaaa.0)));
                    }
                }
                _ => {}
            }
        }

        Ok(())
    }

    /// Return the collected records only when the closing SOA was seen.
    fn into_records(self) -> Result<Vec<(String, IpAddr)>, Box<dyn std::error::Error>> {
        if self.complete {
            Ok(self.records)
        } else {
            Err("AXFR transfer ended before the closing SOA".into())
        }
    }
}

/// DNS dynamic update client that sends RFC 2136 updates over TCP to the hickory-dns server.
pub(crate) struct DnsUpdater {
    server_addr: SocketAddr,
    tcp_timeout: Duration,
    axfr_timeout: Duration,
    zone: Name,
    signer: TSigner,
    /// (network as u32, prefix_len, reverse zone name) for IPv4 PTR
    ipv4_ptr_zones: Vec<(u32, u8, Name)>,
    /// Whether ULA IPv6 PTR records are published.
    ///
    /// fc00::/7 spans two reverse zones, `c.f.ip6.arpa` (fc00::/8) and
    /// `d.f.ip6.arpa` (fd00::/8), so the zone is derived per address.
    ula_ptr_enabled: bool,
}

impl DnsUpdater {
    /// Create a DNS UPDATE client for `zone`.
    ///
    /// `zone` is normalized to an absolute name so it compares equal to
    /// wire-decoded (FQDN) records regardless of how the CLI spelled it.
    pub fn new(server_addr: SocketAddr, mut zone: Name, signer: TSigner) -> Self {
        zone.set_fqdn(true);
        let (tcp_timeout, axfr_timeout) = if is_loopback(server_addr.ip()) {
            (LOOPBACK_TCP_TIMEOUT, LOOPBACK_AXFR_TIMEOUT)
        } else {
            (TCP_TIMEOUT, AXFR_TIMEOUT)
        };
        Self {
            server_addr,
            tcp_timeout,
            axfr_timeout,
            zone,
            signer,
            ipv4_ptr_zones: vec![],
            ula_ptr_enabled: false,
        }
    }

    /// Configure reverse PTR zones.
    /// `ipv4_subnets`: list of (network_addr, prefix_len); /8, /16, /24 boundaries supported.
    /// `ula`: if true, enables ULA PTR via `c.f.ip6.arpa` (fc00::/8) and
    /// `d.f.ip6.arpa` (fd00::/8).
    #[must_use = "builder result is unused"]
    pub fn with_ptr_zones(mut self, ipv4_subnets: &[(Ipv4Addr, u8)], ula: bool) -> Self {
        self.ipv4_ptr_zones = ipv4_subnets
            .iter()
            .map(|(net, prefix_len)| {
                (
                    u32::from(*net),
                    *prefix_len,
                    ipv4_zone_name(*net, *prefix_len),
                )
            })
            .collect();
        if ula {
            self.ula_ptr_enabled = true;
        }
        self
    }

    // -- generic helpers (eliminates upsert_a/upsert_aaaa and delete_a/delete_aaaa duplication) --

    /// Add a record (A or AAAA), appending to any existing RRset so multiple
    /// addresses per host work.
    async fn upsert_record(
        &self,
        hostname: &str,
        rtype: RecordType,
        rdata: RData,
        ttl: u32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let name = Name::from_ascii(hostname)?.append_domain(&self.zone)?;
        self.upsert_record_at(name, rtype, rdata, ttl).await
    }

    /// Add a record at an already-qualified owner name, appending to any
    /// existing RRset so multiple addresses per host work.
    ///
    /// Used for the zone apex, which cannot be expressed as a hostname label.
    async fn upsert_record_at(
        &self,
        name: Name,
        rtype: RecordType,
        rdata: RData,
        ttl: u32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let msg = append_record_update(name, rtype, rdata, ttl, &self.zone);
        let response = self.send_tcp(msg).await?;
        check_response(&response)?;
        Ok(())
    }

    /// Delete a single record by rdata (A or AAAA).
    async fn delete_record(
        &self,
        hostname: &str,
        rtype: RecordType,
        rdata: RData,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let name = Name::from_ascii(hostname)?.append_domain(&self.zone)?;
        let mut rrset = RecordSet::new(name, rtype, 0);
        rrset.add_rdata(rdata);
        let msg = update_message::delete_by_rdata(rrset, self.zone.clone(), false);
        let response = self.send_tcp(msg).await?;
        check_response(&response)?;
        Ok(())
    }

    /// Create or append an AAAA record.
    ///
    /// # Errors
    ///
    /// Returns an error if the DNS UPDATE request fails or the server rejects it.
    pub async fn upsert_aaaa(
        &self,
        hostname: &str,
        addr: Ipv6Addr,
        ttl: u32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.upsert_record(hostname, RecordType::AAAA, RData::AAAA(addr.into()), ttl)
            .await
    }

    /// Create or append an A record.
    ///
    /// # Errors
    ///
    /// Returns an error if the DNS UPDATE request fails or the server rejects it.
    pub async fn upsert_a(
        &self,
        hostname: &str,
        addr: Ipv4Addr,
        ttl: u32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.upsert_record(hostname, RecordType::A, RData::A(addr.into()), ttl)
            .await
    }

    /// Create or append an AAAA record at the zone apex (`<zone>.` itself).
    ///
    /// # Errors
    ///
    /// Returns an error if the DNS UPDATE request fails or the server rejects it.
    pub async fn upsert_apex_aaaa(
        &self,
        addr: Ipv6Addr,
        ttl: u32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.upsert_record_at(
            self.zone.clone(),
            RecordType::AAAA,
            RData::AAAA(addr.into()),
            ttl,
        )
        .await
    }

    /// Create or append an A record at the zone apex (`<zone>.` itself).
    ///
    /// # Errors
    ///
    /// Returns an error if the DNS UPDATE request fails or the server rejects it.
    pub async fn upsert_apex_a(
        &self,
        addr: Ipv4Addr,
        ttl: u32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.upsert_record_at(self.zone.clone(), RecordType::A, RData::A(addr.into()), ttl)
            .await
    }

    /// Delete a specific AAAA record.
    ///
    /// # Errors
    ///
    /// Returns an error if the DNS UPDATE request fails or the server rejects it.
    pub async fn delete_aaaa(
        &self,
        hostname: &str,
        addr: Ipv6Addr,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.delete_record(hostname, RecordType::AAAA, RData::AAAA(addr.into()))
            .await
    }

    /// Delete a specific A record.
    ///
    /// # Errors
    ///
    /// Returns an error if the DNS UPDATE request fails or the server rejects it.
    pub async fn delete_a(
        &self,
        hostname: &str,
        addr: Ipv4Addr,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.delete_record(hostname, RecordType::A, RData::A(addr.into()))
            .await
    }

    /// Upsert a PTR record, replacing any existing PTR RRset in one UPDATE.
    /// Silently skips IPs with no configured reverse zone.
    ///
    /// # Errors
    ///
    /// Returns an error if the PTR update fails or the server rejects it.
    pub async fn upsert_ptr(
        &self,
        addr: IpAddr,
        hostname: &str,
        ttl: u32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some((ptr_name, rev_zone)) = self.ptr_location(addr) else {
            return Ok(());
        };
        let target = self.ptr_target(hostname)?;
        let msg = ptr_upsert_update(ptr_name, rev_zone, target, ttl);
        let response = self.send_tcp(msg).await?;
        check_response(&response)?;
        Ok(())
    }

    /// Delete a PTR record only when it still points at hostname.
    ///
    /// RFC 2136 delete-by-rdata removes a specific PTR target; if the reverse
    /// name now points at a different hostname (e.g. after a DHCP rename), the
    /// update is a no-op and the new target is left untouched.
    ///
    /// # Errors
    ///
    /// Returns an error if the PTR delete fails or the server rejects it.
    pub async fn delete_ptr_if_target(
        &self,
        addr: IpAddr,
        hostname: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some((ptr_name, rev_zone)) = self.ptr_location(addr) else {
            return Ok(());
        };
        let target = self.ptr_target(hostname)?;
        let mut rrset = RecordSet::new(ptr_name, RecordType::PTR, 0);
        rrset.add_rdata(RData::PTR(PtrRData(target)));
        let msg = update_message::delete_by_rdata(rrset, rev_zone, false);
        let response = self.send_tcp(msg).await?;
        check_response(&response)?;
        Ok(())
    }

    /// Resolve the PTR owner name and reverse zone for `addr`.
    ///
    /// Returns `None` when no reverse zone is configured for the address or
    /// when ULA PTR publishing is disabled.
    fn ptr_location(&self, addr: IpAddr) -> Option<(Name, Name)> {
        match addr {
            IpAddr::V4(ip) => {
                let zone = self.find_ipv4_ptr_zone(ip).cloned()?;
                Some((ipv4_ptr_name(ip), zone))
            }
            IpAddr::V6(ip) if if_ipv6_in_private_subnet(&ip) => {
                let zone = self.ula_reverse_zone(ip)?;
                Some((ipv6_ptr_name(ip), zone))
            }
            _ => None,
        }
    }

    /// Build the fully qualified PTR target name for a bare hostname.
    fn ptr_target(&self, hostname: &str) -> Result<Name, Box<dyn std::error::Error>> {
        Ok(Name::from_ascii(hostname)?.append_domain(&self.zone)?)
    }

    fn find_ipv4_ptr_zone(&self, addr: Ipv4Addr) -> Option<&Name> {
        let addr_u32 = u32::from(addr);
        self.ipv4_ptr_zones
            .iter()
            .filter(|(net, prefix_len, _)| {
                if *prefix_len == 0 {
                    return true;
                }
                let shift = 32u8.saturating_sub(*prefix_len);
                (addr_u32 >> shift) == (net >> shift)
            })
            .max_by_key(|(_, prefix_len, _)| *prefix_len)
            .map(|(_, _, name)| name)
    }

    /// Reverse zone for a ULA address, or `None` when ULA PTR is disabled.
    fn ula_reverse_zone(&self, addr: Ipv6Addr) -> Option<Name> {
        self.ula_ptr_enabled.then(|| ula_reverse_zone_name(addr))
    }

    /// Send a DNS UPDATE over TCP and authenticate the TSIG-signed response.
    /// Opens a fresh connection per call — simpler and avoids CLOSE_WAIT
    /// leaks caused by server-side idle-timeout disconnects.
    async fn send_tcp(&self, mut msg: Message) -> Result<Message, Box<dyn std::error::Error>> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let Some(mut verifier) = msg.finalize(&self.signer, now)? else {
            return Err("DNS UPDATE request was not signed".into());
        };
        let request_id = msg.metadata.id;
        let request_op_code = msg.metadata.op_code;
        let bytes = msg.to_vec()?;
        let len_bytes = u16::try_from(bytes.len())?.to_be_bytes();
        let tcp_timeout = self.tcp_timeout;

        let mut stream = timeout(tcp_timeout, TcpStream::connect(self.server_addr))
            .await
            .map_err(|_| -> Box<dyn std::error::Error> {
                format!(
                    "DNS TCP connect timeout after {}s to {}",
                    tcp_timeout.as_secs(),
                    self.server_addr
                )
                .into()
            })??;

        let result = timeout(tcp_timeout, async {
            stream.write_all(&len_bytes).await?;
            stream.write_all(&bytes).await?;
            stream.flush().await?;
            let (response_bytes, _) = read_tcp_message(&mut stream).await?;
            let response = verifier.verify(&response_bytes)?.into_message();
            validate_response_header(&response, request_id, request_op_code)?;
            check_response(&response)?;
            Ok::<_, Box<dyn std::error::Error>>(response)
        })
        .await
        .map_err(|_| -> Box<dyn std::error::Error> {
            format!(
                "DNS TCP timeout after {}s to {}",
                tcp_timeout.as_secs(),
                self.server_addr
            )
            .into()
        })??;

        Ok(result)
    }

    // -- AXFR (uses its own connection -- streaming protocol) --

    /// Fetch all A and AAAA records in the zone via a signed AXFR (RFC 5936).
    ///
    /// Returns `(hostname, IpAddr)` pairs where `hostname` is the lowercased
    /// relative descendant name under the zone apex (e.g. `foo.lan.` and
    /// `a.b.lan.` in zone `lan.` yield `"foo"` and `"a.b"`). Apex records have
    /// no relative name and are excluded, as are records other than A and AAAA.
    ///
    /// The AXFR query and every response frame are authenticated with TSIG, and
    /// only a complete transfer framed by matching zone-apex SOA records is
    /// returned.
    ///
    /// Requires `axfr_policy = "AllowSigned"` in the server config.
    ///
    /// # Errors
    ///
    /// Returns an error if the TCP connection, TSIG authentication, AXFR
    /// framing, transfer completeness checks, or message decoding fails, or if
    /// the transfer exceeds the message, answer, or wire-size limits.
    pub async fn axfr_records(&self) -> Result<Vec<(String, IpAddr)>, Box<dyn std::error::Error>> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let query = Query::new(self.zone.clone(), RecordType::AXFR);
        let mut msg = Message::query();
        msg.add_query(query);
        let Some(mut verifier) = msg.finalize(&self.signer, now)? else {
            return Err("AXFR request was not signed".into());
        };
        let request_id = msg.metadata.id;
        let bytes = msg.to_vec()?;
        let len = u16::try_from(bytes.len())?;

        let zone = &self.zone;
        let addr = self.server_addr;
        let axfr_timeout = self.axfr_timeout;

        let records = timeout(axfr_timeout, async move {
            let mut stream = TcpStream::connect(addr).await?;
            stream.write_all(&len.to_be_bytes()).await?;
            stream.write_all(&bytes).await?;
            stream.flush().await?;

            let mut collector = AxfrCollector::new(Cow::Borrowed(zone), request_id);
            while !collector.is_complete() {
                let (response_bytes, _) = match read_tcp_message(&mut stream).await {
                    Ok(frame) => frame,
                    Err(error) => {
                        return Err(format!(
                            "AXFR transfer incomplete before closing SOA: {error}"
                        )
                        .into());
                    }
                };
                let response = verifier.verify(&response_bytes)?.into_message();
                collector.push_response(response, response_bytes.len())?;
            }
            collector.into_records()
        })
        .await
        .map_err(|_| -> Box<dyn std::error::Error> {
            format!("AXFR timeout after {}s to {}", axfr_timeout.as_secs(), addr).into()
        })??;
        Ok(records)
    }
}

/// Build the PTR owner name for an IPv4 address.
/// e.g. 192.168.3.5 -> `5.3.168.192.in-addr.arpa.`
fn ipv4_ptr_name(addr: Ipv4Addr) -> Name {
    let [o0, o1, o2, o3] = addr.octets();
    Name::from_ascii(format!("{}.{}.{}.{}.in-addr.arpa.", o3, o2, o1, o0)).expect("always valid")
}

/// Build the PTR owner name for an IPv6 address (nibble-reversed).
fn ipv6_ptr_name(addr: Ipv6Addr) -> Name {
    let nibbles: String = addr
        .octets()
        .iter()
        .rev()
        .flat_map(|b| {
            let lo = char::from_digit(u32::from(b & 0x0f), 16)
                .expect("low nibble is a valid base-16 digit");
            let hi = char::from_digit(u32::from(b >> 4), 16)
                .expect("high nibble is a valid base-16 digit");
            [lo, '.', hi, '.']
        })
        .collect();
    Name::from_ascii(format!("{}ip6.arpa.", nibbles)).expect("always valid")
}

/// Derive the reverse zone name for a ULA (fc00::/7) address.
///
/// fc00::/7 is split across two reverse zones: `fc00::/8` reverses into
/// `c.f.ip6.arpa` and `fd00::/8` into `d.f.ip6.arpa`.
fn ula_reverse_zone_name(addr: Ipv6Addr) -> Name {
    let [first, ..] = addr.octets();
    let label = if (first & 0x01) == 0 { "c" } else { "d" };
    Name::from_ascii(format!("{label}.f.ip6.arpa.")).expect("always valid")
}

/// Derive the reverse zone name for an IPv4 subnet (only /8, /16, /24 boundaries).
fn ipv4_zone_name(net: Ipv4Addr, prefix_len: u8) -> Name {
    let [o0, o1, o2, _] = net.octets();
    let s = match prefix_len {
        24..=32 => format!("{o2}.{o1}.{o0}.in-addr.arpa."),
        16..=23 => format!("{o1}.{o0}.in-addr.arpa."),
        8..=15 => format!("{o0}.in-addr.arpa."),
        _ => "in-addr.arpa.".to_string(),
    };
    Name::from_ascii(&s).expect("always valid")
}

/// Extract the lowercased relative descendant name under the zone apex.
///
/// e.g. `"foo.lan."` with zone `"lan."` -> `Some("foo")` and `"a.b.lan."` with
/// zone `"lan."` -> `Some("a.b")`. Returns `None` for the apex itself or for
/// names outside the zone.
fn extract_hostname(name: &Name, zone: &Name) -> Option<String> {
    let n = name.to_ascii().to_lowercase();
    let z = zone.to_ascii().to_lowercase();
    let n = n.trim_end_matches('.');
    let z = z.trim_end_matches('.');
    if n == z {
        return None; // apex record
    }
    let suffix = format!(".{z}");
    n.strip_suffix(&suffix).map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use hickory_proto::rr::rdata::SOA;
    use hickory_proto::rr::rdata::tsig::TsigAlgorithm;
    use hickory_proto::rr::{DNSClass, TSigResponseContext};
    use tokio::net::TcpListener;

    use super::*;

    const AXFR_TEST_ID: u16 = 0x1234;

    fn test_zone() -> Name {
        Name::from_ascii("lan.").unwrap()
    }

    fn test_collector() -> AxfrCollector<'static> {
        AxfrCollector::new(Cow::Owned(test_zone()), AXFR_TEST_ID)
    }

    fn test_signer() -> TSigner {
        TSigner::new(
            b"test-update-key".to_vec(),
            TsigAlgorithm::HmacSha256,
            Name::from_ascii("update-key.").unwrap(),
            300,
        )
        .expect("test TSIG signer is valid")
    }

    fn test_updater(addr: SocketAddr) -> DnsUpdater {
        DnsUpdater::new(addr, test_zone(), test_signer())
    }

    #[test]
    fn dns_updater_normalizes_relative_zone_to_fqdn() {
        let updater = DnsUpdater::new(
            SocketAddr::from(([127, 0, 0, 1], 53)),
            Name::from_ascii("lan").unwrap(),
            test_signer(),
        );
        assert!(updater.zone.is_fqdn());
        assert_eq!(updater.zone, test_zone());
    }

    #[test]
    fn loopback_dns_server_uses_shorter_timeouts_than_remote() {
        let remote = DnsUpdater::new("192.0.2.1:53".parse().unwrap(), test_zone(), test_signer());
        assert_eq!(remote.tcp_timeout, TCP_TIMEOUT);
        assert_eq!(remote.axfr_timeout, AXFR_TIMEOUT);
        for addr in ["127.0.0.1:53", "[::1]:53", "[::ffff:127.0.0.1]:53"] {
            let local = DnsUpdater::new(addr.parse().unwrap(), test_zone(), test_signer());
            assert_eq!(local.tcp_timeout, LOOPBACK_TCP_TIMEOUT, "{addr}");
            assert_eq!(local.axfr_timeout, LOOPBACK_AXFR_TIMEOUT, "{addr}");
        }
    }

    fn soa_record(owner: &str, serial: u32) -> Record {
        Record::from_rdata(
            Name::from_ascii(owner).unwrap(),
            300,
            RData::SOA(SOA::new(
                Name::from_ascii("ns.lan.").unwrap(),
                Name::from_ascii("hostmaster.lan.").unwrap(),
                serial,
                3600,
                600,
                86400,
                300,
            )),
        )
    }

    fn a_record(owner: &str, addr: Ipv4Addr) -> Record {
        Record::from_rdata(Name::from_ascii(owner).unwrap(), 300, RData::A(addr.into()))
    }

    fn aaaa_record(owner: &str, addr: Ipv6Addr) -> Record {
        Record::from_rdata(
            Name::from_ascii(owner).unwrap(),
            300,
            RData::AAAA(addr.into()),
        )
    }

    fn axfr_frame(answers: Vec<Record>) -> Message {
        let mut message = Message::response(AXFR_TEST_ID, OpCode::Query);
        message.answers = answers;
        message
    }

    fn sign_response(mut response: Message, signer: &TSigner, request: &Message) -> Message {
        let request_tsig = request
            .signature()
            .expect("test request is TSIG-signed")
            .data
            .clone();
        let unsigned = response.to_vec().expect("encode unsigned test response");
        let context = TSigResponseContext::new(
            request.metadata.id,
            request_tsig.time,
            signer.clone(),
            request_tsig.mac,
            None,
        );
        let signature = context.sign(&unsigned).expect("sign test response");
        response.set_signature(signature);
        response
    }

    async fn send_frame(stream: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
        let len = u16::try_from(bytes.len()).expect("test response fits in a u16");
        stream.write_all(&len.to_be_bytes()).await?;
        stream.write_all(bytes).await?;
        stream.flush().await
    }

    #[test]
    fn ipv4_ptr_name_is_reversed_octets() {
        assert_eq!(
            ipv4_ptr_name(Ipv4Addr::new(192, 168, 3, 5)).to_ascii(),
            "5.3.168.192.in-addr.arpa."
        );
    }

    #[test]
    fn ipv4_zone_name_handles_prefixes() {
        assert_eq!(
            ipv4_zone_name(Ipv4Addr::new(10, 0, 0, 0), 24).to_ascii(),
            "0.0.10.in-addr.arpa."
        );
        assert_eq!(
            ipv4_zone_name(Ipv4Addr::new(172, 16, 0, 0), 16).to_ascii(),
            "16.172.in-addr.arpa."
        );
        assert_eq!(
            ipv4_zone_name(Ipv4Addr::new(192, 168, 0, 0), 8).to_ascii(),
            "192.in-addr.arpa."
        );
    }

    #[test]
    fn ipv6_ptr_name_ends_with_reversed_prefix() {
        let addr: Ipv6Addr = "fd12:3456:789a::1".parse().unwrap();
        let name = ipv6_ptr_name(addr).to_ascii();
        assert!(
            name.ends_with("a.9.8.7.6.5.4.3.2.1.d.f.ip6.arpa."),
            "{name}"
        );
        assert!(name.contains("1.0.0.0."), "{name}");
    }

    #[test]
    fn ula_reverse_zone_follows_first_byte() {
        let fc: Ipv6Addr = "fc12:3456:789a::1".parse().unwrap();
        let fd: Ipv6Addr = "fd12:3456:789a::1".parse().unwrap();
        assert_eq!(ula_reverse_zone_name(fc).to_ascii(), "c.f.ip6.arpa.");
        assert_eq!(ula_reverse_zone_name(fd).to_ascii(), "d.f.ip6.arpa.");
    }

    #[test]
    fn extract_hostname_returns_lowercased_relative_descendant() {
        let zone = Name::from_ascii("lan.").unwrap();
        assert_eq!(
            extract_hostname(&Name::from_ascii("foo.lan.").unwrap(), &zone).as_deref(),
            Some("foo")
        );
        assert_eq!(
            extract_hostname(&Name::from_ascii("a.b.lan.").unwrap(), &zone).as_deref(),
            Some("a.b")
        );
        assert_eq!(
            extract_hostname(&Name::from_ascii("A.B.LAN.").unwrap(), &zone).as_deref(),
            Some("a.b")
        );
        assert_eq!(
            extract_hostname(&Name::from_ascii("lan.").unwrap(), &zone),
            None
        );
        assert_eq!(
            extract_hostname(&Name::from_ascii("foo.example.").unwrap(), &zone),
            None
        );
    }

    #[test]
    fn ptr_upsert_update_deletes_then_adds_ptr() {
        let ptr_name = ipv4_ptr_name(Ipv4Addr::new(192, 168, 1, 42));
        let rev_zone = ipv4_zone_name(Ipv4Addr::new(192, 168, 1, 0), 24);
        let target = Name::from_ascii("host.lan.").unwrap();
        let message = ptr_upsert_update(ptr_name.clone(), rev_zone.clone(), target.clone(), 300);

        assert_eq!(message.metadata.op_code, OpCode::Update);
        assert_eq!(message.queries.len(), 1);
        let zone = message.queries.first().expect("one zone section");
        assert_eq!(zone.name, rev_zone);
        assert_eq!(zone.query_type, RecordType::SOA);
        assert_eq!(zone.query_class, DNSClass::IN);
        assert!(message.prerequisites().is_empty());

        let updates = message.updates();
        assert_eq!(updates.len(), 2);
        let delete = updates.first().expect("delete update");
        assert_eq!(delete.name, ptr_name);
        assert_eq!(delete.dns_class, DNSClass::ANY);
        assert_eq!(delete.ttl, 0);
        assert_eq!(delete.data, RData::Update0(RecordType::PTR));
        assert_eq!(delete.record_type(), RecordType::PTR);

        let add = updates.get(1).expect("add update");
        assert_eq!(add.name, ptr_name);
        assert_eq!(add.dns_class, DNSClass::IN);
        assert_eq!(add.ttl, 300);
        assert_eq!(add.data, RData::PTR(PtrRData(target)));
    }

    #[test]
    fn append_record_update_has_no_prerequisites_and_one_update() {
        let zone = test_zone();
        let name = Name::from_ascii("host.lan.").unwrap();
        let addr = Ipv4Addr::new(192, 168, 1, 77);
        let message = append_record_update(
            name.clone(),
            RecordType::A,
            RData::A(addr.into()),
            600,
            &zone,
        );

        assert_eq!(message.metadata.op_code, OpCode::Update);
        assert_eq!(message.queries.len(), 1);
        let query = message.queries.first().expect("one zone section");
        assert_eq!(query.name, zone);
        assert_eq!(query.query_type, RecordType::SOA);
        assert!(message.prerequisites().is_empty());

        let updates = message.updates();
        assert_eq!(updates.len(), 1);
        let update = updates.first().expect("one update");
        assert_eq!(update.name, name);
        assert_eq!(update.dns_class, DNSClass::IN);
        assert_eq!(update.ttl, 600);
        assert_eq!(update.data, RData::A(addr.into()));
    }

    #[test]
    fn axfr_collector_borrows_zone_name_without_cloning() {
        let zone = test_zone();
        let borrowed = AxfrCollector::new(Cow::Borrowed(&zone), AXFR_TEST_ID);
        assert!(matches!(&borrowed.zone, Cow::Borrowed(_)));
        let owned = AxfrCollector::new(Cow::Owned(zone), AXFR_TEST_ID);
        assert!(matches!(&owned.zone, Cow::Owned(_)));
    }

    #[test]
    fn axfr_collector_consumes_owned_response_and_keeps_opening_soa() {
        let mut collector = test_collector();
        collector
            .push_response(
                axfr_frame(vec![
                    soa_record("lan.", 7),
                    a_record("foo.lan.", Ipv4Addr::new(192, 168, 1, 10)),
                    soa_record("lan.", 7),
                ]),
                100,
            )
            .unwrap();
        assert!(collector.is_complete());
        assert!(matches!(&collector.opening_soa, Some(RData::SOA(_))));
    }

    #[test]
    fn axfr_collector_accepts_valid_transfer() {
        let mut collector = test_collector();
        collector
            .push_response(
                axfr_frame(vec![
                    soa_record("lan.", 7),
                    a_record("foo.lan.", Ipv4Addr::new(192, 168, 1, 10)),
                    aaaa_record("bar.lan.", "fd00::1".parse().unwrap()),
                ]),
                100,
            )
            .unwrap();
        assert!(!collector.is_complete());

        collector
            .push_response(
                axfr_frame(vec![
                    a_record("a.b.lan.", Ipv4Addr::new(192, 168, 1, 11)),
                    soa_record("lan.", 7),
                ]),
                100,
            )
            .unwrap();
        assert!(collector.is_complete());
        assert_eq!(
            collector.into_records().unwrap(),
            vec![
                (
                    "foo".to_string(),
                    IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))
                ),
                ("bar".to_string(), IpAddr::V6("fd00::1".parse().unwrap())),
                (
                    "a.b".to_string(),
                    IpAddr::V4(Ipv4Addr::new(192, 168, 1, 11))
                ),
            ]
        );
    }

    #[test]
    fn axfr_collector_accepts_apex_soa_with_relative_zone_name() {
        // `--zone lan` (no trailing dot) parses as a relative Name, while
        // wire-decoded records are absolute (`lan.`).
        let mut collector =
            AxfrCollector::new(Cow::Owned(Name::from_ascii("lan").unwrap()), AXFR_TEST_ID);
        collector
            .push_response(
                axfr_frame(vec![
                    soa_record("lan.", 7),
                    a_record("foo.lan.", Ipv4Addr::new(192, 168, 1, 10)),
                    soa_record("lan.", 7),
                ]),
                100,
            )
            .unwrap();
        assert!(collector.is_complete());
        assert_eq!(
            collector.into_records().unwrap(),
            vec![(
                "foo".to_string(),
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
            )]
        );
    }

    #[test]
    fn axfr_collector_rejects_incomplete_transfer() {
        let mut collector = test_collector();
        collector
            .push_response(axfr_frame(vec![soa_record("lan.", 1)]), 10)
            .unwrap();
        assert!(!collector.is_complete());
        assert!(collector.into_records().is_err());
    }

    #[test]
    fn axfr_collector_rejects_empty_response() {
        let mut collector = test_collector();
        assert!(collector.push_response(axfr_frame(Vec::new()), 10).is_err());
    }

    #[test]
    fn axfr_collector_rejects_missing_closing_soa() {
        let mut collector = test_collector();
        collector
            .push_response(
                axfr_frame(vec![
                    soa_record("lan.", 1),
                    a_record("foo.lan.", Ipv4Addr::new(192, 168, 1, 10)),
                ]),
                10,
            )
            .unwrap();
        collector
            .push_response(
                axfr_frame(vec![a_record("bar.lan.", Ipv4Addr::new(192, 168, 1, 11))]),
                10,
            )
            .unwrap();
        assert!(!collector.is_complete());
        assert!(collector.into_records().is_err());
    }

    #[test]
    fn axfr_collector_rejects_mismatched_closing_soa() {
        let mut collector = test_collector();
        collector
            .push_response(axfr_frame(vec![soa_record("lan.", 1)]), 10)
            .unwrap();
        let err = collector
            .push_response(axfr_frame(vec![soa_record("lan.", 2)]), 10)
            .unwrap_err();
        assert!(err.to_string().contains("does not match"), "{err}");
    }

    #[test]
    fn axfr_collector_rejects_non_apex_opening_soa() {
        let mut collector = test_collector();
        assert!(
            collector
                .push_response(axfr_frame(vec![soa_record("child.lan.", 1)]), 10)
                .is_err()
        );

        let mut collector = test_collector();
        assert!(
            collector
                .push_response(
                    axfr_frame(vec![a_record("lan.", Ipv4Addr::new(192, 168, 1, 1))]),
                    10,
                )
                .is_err()
        );
    }

    #[test]
    fn axfr_collector_rejects_child_soa() {
        let mut collector = test_collector();
        collector
            .push_response(axfr_frame(vec![soa_record("lan.", 1)]), 10)
            .unwrap();
        let err = collector
            .push_response(axfr_frame(vec![soa_record("child.lan.", 1)]), 10)
            .unwrap_err();
        assert!(err.to_string().contains("zone apex"), "{err}");
    }

    #[test]
    fn axfr_collector_rejects_answer_after_closing_soa() {
        let mut collector = test_collector();
        let err = collector
            .push_response(
                axfr_frame(vec![
                    soa_record("lan.", 1),
                    soa_record("lan.", 1),
                    a_record("foo.lan.", Ipv4Addr::new(192, 168, 1, 10)),
                ]),
                10,
            )
            .unwrap_err();
        assert!(err.to_string().contains("final answer"), "{err}");
    }

    #[test]
    fn axfr_collector_rejects_response_after_closing_soa() {
        let mut collector = test_collector();
        collector
            .push_response(
                axfr_frame(vec![soa_record("lan.", 1), soa_record("lan.", 1)]),
                10,
            )
            .unwrap();
        assert!(collector.is_complete());
        let err = collector
            .push_response(
                axfr_frame(vec![a_record("foo.lan.", Ipv4Addr::new(192, 168, 1, 10))]),
                10,
            )
            .unwrap_err();
        assert!(err.to_string().contains("after the closing SOA"), "{err}");
    }

    #[test]
    fn axfr_collector_rejects_wrong_message_id() {
        let mut collector = test_collector();
        let mut frame = axfr_frame(vec![soa_record("lan.", 1)]);
        frame.metadata.id = AXFR_TEST_ID.wrapping_add(1);
        let err = collector.push_response(frame, 10).unwrap_err();
        assert!(err.to_string().contains("ID mismatch"), "{err}");
    }

    #[test]
    fn axfr_collector_rejects_truncated_response() {
        let mut collector = test_collector();
        let mut frame = axfr_frame(vec![soa_record("lan.", 1)]);
        frame.metadata.truncation = true;
        let err = collector.push_response(frame, 10).unwrap_err();
        assert!(err.to_string().contains("truncated"), "{err}");
    }

    #[test]
    fn axfr_collector_rejects_wrong_metadata_and_rcode() {
        let mut collector = test_collector();
        let mut frame = axfr_frame(vec![soa_record("lan.", 1)]);
        frame.metadata.op_code = OpCode::Update;
        assert!(collector.push_response(frame, 10).is_err());

        let mut collector = test_collector();
        let mut frame = axfr_frame(vec![soa_record("lan.", 1)]);
        frame.metadata.response_code = ResponseCode::Refused;
        assert!(collector.push_response(frame, 10).is_err());

        let mut collector = test_collector();
        let mut frame = axfr_frame(vec![soa_record("lan.", 1)]);
        frame.metadata.message_type = MessageType::Query;
        assert!(collector.push_response(frame, 10).is_err());
    }

    #[test]
    fn axfr_collector_enforces_message_limit() {
        let mut collector = test_collector();
        collector
            .push_response(axfr_frame(vec![soa_record("lan.", 1)]), 1)
            .unwrap();
        for _ in 1..AXFR_MAX_MESSAGES {
            collector
                .push_response(
                    axfr_frame(vec![a_record("foo.lan.", Ipv4Addr::LOCALHOST)]),
                    1,
                )
                .unwrap();
        }
        let err = collector
            .push_response(
                axfr_frame(vec![a_record("foo.lan.", Ipv4Addr::LOCALHOST)]),
                1,
            )
            .unwrap_err();
        assert!(err.to_string().contains("messages"), "{err}");
    }

    #[test]
    fn axfr_collector_enforces_answer_limit() {
        let mut collector = test_collector();
        let mut answers = Vec::with_capacity(AXFR_MAX_ANSWERS);
        answers.push(soa_record("lan.", 1));
        for _ in 1..AXFR_MAX_ANSWERS {
            answers.push(a_record("foo.lan.", Ipv4Addr::LOCALHOST));
        }
        collector.push_response(axfr_frame(answers), 10).unwrap();
        let err = collector
            .push_response(axfr_frame(vec![soa_record("lan.", 1)]), 10)
            .unwrap_err();
        assert!(err.to_string().contains("answers"), "{err}");
    }

    #[test]
    fn axfr_collector_enforces_wire_byte_limit() {
        let mut collector = test_collector();
        collector
            .push_response(axfr_frame(vec![soa_record("lan.", 1)]), AXFR_MAX_WIRE_BYTES)
            .unwrap();
        let err = collector
            .push_response(
                axfr_frame(vec![a_record("foo.lan.", Ipv4Addr::LOCALHOST)]),
                1,
            )
            .unwrap_err();
        assert!(err.to_string().contains("wire bytes"), "{err}");
    }

    #[tokio::test]
    async fn tcp_message_reader_rejects_zero_length_frame() {
        let mut input: &[u8] = &[0, 0];
        let err = read_tcp_message(&mut input).await.unwrap_err();
        assert!(err.to_string().contains("zero-length"), "{err}");
    }

    #[tokio::test]
    async fn signed_update_response_is_accepted() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let signer = test_signer();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (_, request) = read_tcp_message(&mut stream).await.unwrap();
            let response = Message::response(request.metadata.id, request.metadata.op_code);
            let signed = sign_response(response, &signer, &request);
            send_frame(&mut stream, &signed.to_vec().unwrap())
                .await
                .unwrap();
            request
        });

        let updater = test_updater(addr);
        updater
            .upsert_a("host", Ipv4Addr::new(192, 168, 1, 20), 300)
            .await
            .unwrap();
        let request = server.await.unwrap();
        assert!(request.signature().is_some());
        assert_eq!(request.metadata.op_code, OpCode::Update);
    }

    #[tokio::test]
    async fn unsigned_update_response_is_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (_, request) = read_tcp_message(&mut stream).await.unwrap();
            let response = Message::response(request.metadata.id, request.metadata.op_code);
            send_frame(&mut stream, &response.to_vec().unwrap())
                .await
                .unwrap();
        });

        let updater = test_updater(addr);
        let err = updater
            .upsert_a("host", Ipv4Addr::new(192, 168, 1, 21), 300)
            .await
            .unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("tsig"),
            "unexpected error: {err}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn wrong_id_update_response_is_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let signer = test_signer();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (_, request) = read_tcp_message(&mut stream).await.unwrap();
            let response = Message::response(request.metadata.id, request.metadata.op_code);
            let mut signed = sign_response(response, &signer, &request);
            signed.metadata.id = request.metadata.id.wrapping_add(1);
            send_frame(&mut stream, &signed.to_vec().unwrap())
                .await
                .unwrap();
        });

        let updater = test_updater(addr);
        let err = updater
            .upsert_a("host", Ipv4Addr::new(192, 168, 1, 22), 300)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("ID mismatch"),
            "unexpected error: {err}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn signed_axfr_request_has_tsig_and_axfr_query() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let signer = test_signer();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (_, request) = read_tcp_message(&mut stream).await.unwrap();
            let opening = soa_record("lan.", 7);
            let mut response = Message::response(request.metadata.id, OpCode::Query);
            response.add_answer(opening.clone());
            response.add_answer(a_record("host.lan.", Ipv4Addr::new(192, 168, 1, 30)));
            response.add_answer(opening);
            let signed = sign_response(response, &signer, &request);
            send_frame(&mut stream, &signed.to_vec().unwrap())
                .await
                .unwrap();
            request
        });

        let updater = test_updater(addr);
        let records = updater.axfr_records().await.unwrap();
        let request = server.await.unwrap();
        assert!(request.signature().is_some());
        assert_eq!(request.metadata.op_code, OpCode::Query);
        assert_eq!(request.queries.len(), 1);
        let query = request.queries.first().expect("one AXFR query");
        assert_eq!(query.name, test_zone());
        assert_eq!(query.query_type, RecordType::AXFR);
        assert_eq!(
            records,
            vec![(
                "host".to_string(),
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 30)),
            )]
        );
    }

    #[tokio::test]
    async fn axfr_with_relative_zone_name_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let signer = test_signer();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (_, request) = read_tcp_message(&mut stream).await.unwrap();
            let opening = soa_record("lan.", 7);
            let mut response = Message::response(request.metadata.id, OpCode::Query);
            response.add_answer(opening.clone());
            response.add_answer(a_record("host.lan.", Ipv4Addr::new(192, 168, 1, 30)));
            response.add_answer(opening);
            let signed = sign_response(response, &signer, &request);
            send_frame(&mut stream, &signed.to_vec().unwrap())
                .await
                .unwrap();
            request
        });

        let updater = DnsUpdater::new(addr, Name::from_ascii("lan").unwrap(), test_signer());
        let records = updater.axfr_records().await.unwrap();
        let request = server.await.unwrap();
        let query = request.queries.first().expect("one AXFR query");
        assert_eq!(query.name, test_zone());
        assert_eq!(
            records,
            vec![(
                "host".to_string(),
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 30)),
            )]
        );
    }

    #[tokio::test]
    async fn unsigned_axfr_response_is_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (_, request) = read_tcp_message(&mut stream).await.unwrap();
            let opening = soa_record("lan.", 7);
            let mut response = Message::response(request.metadata.id, OpCode::Query);
            response.add_answer(opening.clone());
            response.add_answer(opening);
            send_frame(&mut stream, &response.to_vec().unwrap())
                .await
                .unwrap();
        });

        let updater = test_updater(addr);
        let err = updater.axfr_records().await.unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("tsig"),
            "unexpected error: {err}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn tampered_axfr_response_is_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let signer = test_signer();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (_, request) = read_tcp_message(&mut stream).await.unwrap();
            let opening = soa_record("lan.", 7);
            let mut response = Message::response(request.metadata.id, OpCode::Query);
            response.add_answer(opening.clone());
            response.add_answer(a_record("host.lan.", Ipv4Addr::new(192, 168, 1, 30)));
            response.add_answer(opening);
            let mut signed = sign_response(response, &signer, &request);
            let answer = signed
                .answers
                .get_mut(1)
                .expect("test response has an A answer at index 1");
            answer.data = RData::A(Ipv4Addr::new(192, 168, 1, 99).into());
            send_frame(&mut stream, &signed.to_vec().unwrap())
                .await
                .unwrap();
        });

        let updater = test_updater(addr);
        assert!(updater.axfr_records().await.is_err());
        server.await.unwrap();
    }
}
