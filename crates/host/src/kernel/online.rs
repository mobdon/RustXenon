//! Online system messages: the records a title sends through
//! `XMsgStartIORequest` for sessions, search, arbitration and statistics
//! (app 0xFB), the session and network-address records inside them, and
//! the quality-of-service (QoS) answer a lookup hands back.
//!
//! Everything here is pure: records are read from and written to byte
//! slices copied out of guest memory, big-endian as the guest keeps them.
//! A record comes from guest code, so every size, count and pointer is
//! checked before it is used.
//!
//! The layouts follow the console's public system library headers. The
//! fields a title is known to read back are noted on each writer.
//!
//! Nothing here answers a message yet: [`super::xam`] decodes a request
//! for the `XENON_NET_TRACE` log and refuses it. The writers are for the
//! lobby mode that will answer them (see [`super::net::NetMode`]).

use std::fmt;

/// Application that handles sessions, search and statistics.
pub const APP_SESSIONS: u32 = 0xFB;
/// Local users a console signs in (user indices 0..3).
pub const MAX_USERS: u32 = 4;
/// Bound on member counts in join and leave records: far above any real
/// session (a title's own player list is smaller), it only bounds reads.
pub const MAX_MEMBERS: u32 = 64;
/// Bound on property, context, view and spec counts in one record.
pub const MAX_ITEMS: u32 = 64;
/// Bound on the results a search may ask for.
pub const MAX_SEARCH_RESULTS: u32 = 64;
/// Bound on a property value: larger than any string or blob property.
pub const MAX_PROPERTY_SIZE: u32 = 0x1000;

/// Why a record was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordError {
    /// The bytes are fewer than the record needs.
    Short { need: usize, have: usize },
    /// A count or index is above what any real request sends.
    TooLarge {
        field: &'static str,
        value: u32,
        max: u32,
    },
    /// A pointer that must be set is zero, or its range wraps around the
    /// end of guest memory.
    BadPointer(&'static str),
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Short { need, have } => write!(f, "record of {have} bytes, {need} needed"),
            Self::TooLarge { field, value, max } => {
                write!(f, "{field} is {value}, at most {max} allowed")
            }
            Self::BadPointer(field) => write!(f, "pointer {field} is not usable"),
        }
    }
}

impl std::error::Error for RecordError {}

type Result<T> = std::result::Result<T, RecordError>;

/// Big-endian fields of a slice whose length was checked by [`fields`].
struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn u16(&self, at: usize) -> u16 {
        u16::from_be_bytes([self.0[at], self.0[at + 1]])
    }
    fn u32(&self, at: usize) -> u32 {
        u32::from_be_bytes(self.0[at..at + 4].try_into().unwrap())
    }
    fn u64(&self, at: usize) -> u64 {
        u64::from_be_bytes(self.0[at..at + 8].try_into().unwrap())
    }
    fn bytes<const N: usize>(&self, at: usize) -> [u8; N] {
        self.0[at..at + N].try_into().unwrap()
    }
}

fn fields(b: &[u8], need: usize) -> Result<Fields<'_>> {
    if b.len() < need {
        return Err(RecordError::Short {
            need,
            have: b.len(),
        });
    }
    Ok(Fields(b))
}

fn room(out: &mut [u8], need: usize) -> Result<&mut [u8]> {
    let have = out.len();
    out.get_mut(..need).ok_or(RecordError::Short { need, have })
}

fn at_most(field: &'static str, value: u32, max: u32) -> Result<u32> {
    if value > max {
        return Err(RecordError::TooLarge { field, value, max });
    }
    Ok(value)
}

fn user(value: u32) -> Result<u32> {
    at_most("user index", value, MAX_USERS - 1)
}

/// A guest pointer that must be set, to `len` bytes that stay inside the
/// 32-bit guest address space.
pub fn pointer(field: &'static str, at: u32, len: u32) -> Result<u32> {
    if at == 0 || at.checked_add(len).is_none() {
        return Err(RecordError::BadPointer(field));
    }
    Ok(at)
}

/// A pointer that may be zero, but must be set when `count` items follow.
fn array(field: &'static str, at: u32, count: u32, stride: u32) -> Result<u32> {
    if count == 0 {
        return Ok(at);
    }
    pointer(field, at, count * stride)
}

// ---- messages ---------------------------------------------------------------

/// A session, statistics or presence message (app 0xFB).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Message {
    UserSetContext,
    UserSetProperty,
    AchievementWrite,
    SessionCreate,
    SessionDelete,
    SessionJoin,
    SessionLeave,
    SessionStart,
    SessionEnd,
    SessionModify,
    ArbitrationRegister,
    SessionSearch,
    SessionDetails,
    SessionMigrateHost,
    UserReadStats,
    WriteStats,
    FlushStats,
}

/// (message number, message, record size).
const MESSAGES: [(u32, Message, usize); 17] = [
    (0xB_0006, Message::UserSetContext, 0x18),
    (0xB_0007, Message::UserSetProperty, 0x20),
    (0xB_0008, Message::AchievementWrite, 0x8),
    (0xB_0010, Message::SessionCreate, 0x1C),
    (0xB_0011, Message::SessionDelete, 0x10),
    (0xB_0012, Message::SessionJoin, 0x14),
    (0xB_0013, Message::SessionLeave, 0x14),
    (0xB_0014, Message::SessionStart, 0x10),
    (0xB_0015, Message::SessionEnd, 0x10),
    (0xB_0018, Message::SessionModify, 0x10),
    (0xB_001A, Message::ArbitrationRegister, 0x20),
    (0xB_001C, Message::SessionSearch, 0x24),
    (0xB_001D, Message::SessionDetails, 0x18),
    (0xB_001E, Message::SessionMigrateHost, 0x18),
    (0xB_0021, Message::UserReadStats, 0x1C),
    (0xB_0025, Message::WriteStats, 0x18),
    (0xB_0026, Message::FlushStats, 0x18),
];

impl Message {
    pub fn from_number(app: u32, number: u32) -> Option<Self> {
        if app != APP_SESSIONS {
            return None;
        }
        MESSAGES.iter().find(|m| m.0 == number).map(|m| m.1)
    }

    fn entry(self) -> &'static (u32, Message, usize) {
        MESSAGES.iter().find(|m| m.1 == self).unwrap()
    }

    pub fn number(self) -> u32 {
        self.entry().0
    }

    /// Bytes of its input record.
    pub fn record_size(self) -> usize {
        self.entry().2
    }
}

// ---- input records ------------------------------------------------------------

/// Session create (0xB0010). `info` is filled by the system when the host
/// flag (1) is set, and read as the session to join when it is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionCreate {
    pub session: u32,
    pub flags: u32,
    pub public_slots: u32,
    pub private_slots: u32,
    pub user: u32,
    pub info: u32,
    pub nonce: u32,
}

/// Host flag of a session create.
pub const CREATE_HOST: u32 = 1;

/// Delete, start, end and flush: the session and a flags word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionRef {
    pub session: u32,
    pub flags: u32,
}

/// Join or leave (0xB0012, 0xB0013): local users by index, or remote
/// players by user id (XUID), with the private-slot choice for a join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Members {
    pub session: u32,
    pub count: u32,
    pub xuids: u32,
    pub indices: u32,
    pub private_slots: u32,
}

impl Members {
    /// Remote players (by XUID) rather than local users (by index).
    pub fn remote(&self) -> bool {
        self.xuids != 0
    }
}

/// Modify (0xB0018): new flags and slot counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Modify {
    pub session: u32,
    pub flags: u32,
    pub public_slots: u32,
    pub private_slots: u32,
}

/// Arbitration register (0xB001A).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arbitration {
    pub session: u32,
    pub flags: u32,
    pub nonce: u64,
    /// Always 300 from the title seen: a timeout in seconds, by its value.
    pub timeout: u32,
    pub buffer_size: u32,
    pub results: u32,
}

/// The smallest results buffer an arbitration register accepts.
pub const ARBITRATION_RESULTS_SIZE: u32 = 0xE08;

/// Search (0xB001C).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Search {
    pub procedure: u32,
    pub user: u32,
    pub max_results: u32,
    pub property_count: u16,
    pub context_count: u16,
    pub properties: u32,
    pub contexts: u32,
    pub buffer_size: u32,
    pub results: u32,
    pub user_count: u32,
}

/// Get details (0xB001D): a pointer to the buffer size and the buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Details {
    pub session: u32,
    pub size: u32,
    pub details: u32,
}

/// Migrate host (0xB001E): the new session record and the local user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Migrate {
    pub session: u32,
    pub info: u32,
    pub user: u32,
}

/// Write statistics (0xB0025): views of one player's statistics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteStats {
    pub session: u32,
    pub xuid: u64,
    pub view_count: u32,
    pub views: u32,
}

/// User set context (0xB0006).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserContext {
    pub user: u32,
    pub id: u32,
    pub value: u32,
}

/// User set property (0xB0007).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserProperty {
    pub user: u32,
    pub id: u32,
    pub size: u32,
    pub value: u32,
}

/// User read statistics (0xB0021).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadStats {
    pub title: u32,
    pub xuid_count: u32,
    pub xuids: u32,
    pub spec_count: u32,
    pub specs: u32,
    pub buffer_size: u32,
    pub results: u32,
}

/// Achievement write (0xB0008): a count and a pointer to the records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Achievements {
    pub count: u32,
    pub records: u32,
}

/// One decoded input record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Record {
    Create(SessionCreate),
    Session(SessionRef),
    Members(Members),
    Modify(Modify),
    Arbitration(Arbitration),
    Search(Search),
    Details(Details),
    Migrate(Migrate),
    WriteStats(WriteStats),
    Context(UserContext),
    Property(UserProperty),
    ReadStats(ReadStats),
    Achievements(Achievements),
}

/// Decodes and checks the input record of `msg`.
pub fn decode(msg: Message, b: &[u8]) -> Result<Record> {
    let f = fields(b, msg.record_size())?;
    Ok(match msg {
        Message::SessionCreate => Record::Create(SessionCreate {
            session: f.u32(0),
            flags: f.u32(4),
            public_slots: at_most("public slots", f.u32(8), MAX_MEMBERS)?,
            private_slots: at_most("private slots", f.u32(0xC), MAX_MEMBERS)?,
            user: user(f.u32(0x10))?,
            info: pointer("session info", f.u32(0x14), SessionInfo::SIZE as u32)?,
            nonce: pointer("nonce", f.u32(0x18), 8)?,
        }),
        Message::SessionDelete
        | Message::SessionStart
        | Message::SessionEnd
        | Message::FlushStats => Record::Session(SessionRef {
            session: f.u32(0),
            flags: f.u32(4),
        }),
        Message::SessionJoin | Message::SessionLeave => {
            let count = f.u32(4);
            if count == 0 {
                return Err(RecordError::TooLarge {
                    field: "member count (zero)",
                    value: 0,
                    max: MAX_MEMBERS,
                });
            }
            let count = at_most("member count", count, MAX_MEMBERS)?;
            let (xuids, indices) = (f.u32(8), f.u32(0xC));
            // Exactly one list: players by id, or local users by index.
            if (xuids == 0) == (indices == 0) {
                return Err(RecordError::BadPointer("member list"));
            }
            let (xuids, indices) = if xuids != 0 {
                (pointer("xuids", xuids, count * 8)?, 0)
            } else {
                (0, pointer("user indices", indices, count * 4)?)
            };
            Record::Members(Members {
                session: f.u32(0),
                count,
                xuids,
                indices,
                private_slots: f.u32(0x10),
            })
        }
        Message::SessionModify => Record::Modify(Modify {
            session: f.u32(0),
            flags: f.u32(4),
            public_slots: at_most("public slots", f.u32(8), MAX_MEMBERS)?,
            private_slots: at_most("private slots", f.u32(0xC), MAX_MEMBERS)?,
        }),
        Message::ArbitrationRegister => {
            let size = f.u32(0x14);
            Record::Arbitration(Arbitration {
                session: f.u32(0),
                flags: f.u32(4),
                nonce: f.u64(8),
                timeout: f.u32(0x10),
                buffer_size: size,
                results: pointer("arbitration results", f.u32(0x18), size)?,
            })
        }
        Message::SessionSearch => {
            let (props, ctxs) = (f.u16(0xC), f.u16(0xE));
            at_most("property count", props.into(), MAX_ITEMS)?;
            at_most("context count", ctxs.into(), MAX_ITEMS)?;
            let size = f.u32(0x18);
            Record::Search(Search {
                procedure: f.u32(0),
                user: user(f.u32(4))?,
                max_results: at_most("max results", f.u32(8), MAX_SEARCH_RESULTS)?,
                property_count: props,
                context_count: ctxs,
                properties: array("properties", f.u32(0x10), props.into(), PROPERTY_SIZE)?,
                contexts: array("contexts", f.u32(0x14), ctxs.into(), CONTEXT_SIZE)?,
                buffer_size: size,
                results: pointer("search results", f.u32(0x1C), size)?,
                user_count: at_most("user count", f.u32(0x20), MAX_USERS)?,
            })
        }
        Message::SessionDetails => Record::Details(Details {
            session: f.u32(0),
            size: pointer("details size", f.u32(4), 4)?,
            details: pointer("details", f.u32(8), 0)?,
        }),
        Message::SessionMigrateHost => Record::Migrate(Migrate {
            session: f.u32(0),
            info: pointer("session info", f.u32(4), SessionInfo::SIZE as u32)?,
            user: user(f.u32(8))?,
        }),
        Message::WriteStats => {
            let views = f.u32(0x10);
            if views == 0 {
                return Err(RecordError::BadPointer("views (none)"));
            }
            let views = at_most("view count", views, MAX_ITEMS)?;
            Record::WriteStats(WriteStats {
                session: f.u32(0),
                xuid: f.u64(8),
                view_count: views,
                views: pointer("views", f.u32(0x14), 0)?,
            })
        }
        Message::UserSetContext => Record::Context(UserContext {
            user: user(f.u32(0))?,
            id: f.u32(0x10),
            value: f.u32(0x14),
        }),
        Message::UserSetProperty => {
            let size = at_most("property size", f.u32(0x14), MAX_PROPERTY_SIZE)?;
            Record::Property(UserProperty {
                user: user(f.u32(0))?,
                id: f.u32(0x10),
                size,
                value: array("property value", f.u32(0x18), size, 1)?,
            })
        }
        Message::UserReadStats => {
            let (n, specs) = (f.u32(4), f.u32(0xC));
            let n = at_most("xuid count", n, MAX_MEMBERS)?;
            let specs = at_most("spec count", specs, MAX_ITEMS)?;
            let size = f.u32(0x14);
            Record::ReadStats(ReadStats {
                title: f.u32(0),
                xuid_count: n,
                xuids: array("xuids", f.u32(8), n, 8)?,
                spec_count: specs,
                specs: array("specs", f.u32(0x10), specs, STATS_SPEC_SIZE)?,
                buffer_size: size,
                results: pointer("stats results", f.u32(0x18), size)?,
            })
        }
        Message::AchievementWrite => {
            let n = at_most("achievement count", f.u32(0), MAX_ITEMS)?;
            Record::Achievements(Achievements {
                count: n,
                records: array("achievements", f.u32(4), n, 8)?,
            })
        }
    })
}

/// Bytes of one search property record (id, then a typed value).
pub const PROPERTY_SIZE: u32 = 0x18;
/// Bytes of one search context record (id, value).
pub const CONTEXT_SIZE: u32 = 8;
/// Bytes of one statistics spec (view id, column count, column ids).
pub const STATS_SPEC_SIZE: u32 = 0x88;
/// Room the system asks for per search result: the result record and
/// the properties and contexts it carries.
pub const SEARCH_RESULT_ROOM: u32 = 1326;

/// The buffer a search for `max_results` sessions needs: the header
/// (count, pointer), then room for each result.
pub fn search_buffer_size(max_results: u32) -> Result<u32> {
    let n = at_most("max results", max_results, MAX_SEARCH_RESULTS)?;
    Ok(8 + n * SEARCH_RESULT_ROOM)
}

/// The buffer a statistics read needs for `xuids` players and specs
/// with the given column counts.
pub fn read_stats_size(xuids: u32, columns: &[u32]) -> Result<u32> {
    let n = at_most("xuid count", xuids, MAX_MEMBERS)?;
    at_most("spec count", columns.len() as u32, MAX_ITEMS)?;
    let mut size = 8 + (n * 52 + 0x10) * columns.len() as u32;
    for &c in columns {
        size += n * at_most("column count", c, MAX_ITEMS)? * 28;
    }
    Ok(size)
}

// ---- records inside the messages ------------------------------------------------

/// A network address record (XNADDR): the local and online IP addresses,
/// the online port, the Ethernet address and the online service's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct XnAddr {
    pub ina: [u8; 4],
    pub ina_online: [u8; 4],
    pub port_online: u16,
    pub mac: [u8; 6],
    pub online: [u8; 20],
}

impl XnAddr {
    pub const SIZE: usize = 0x24;

    pub fn read(b: &[u8]) -> Result<Self> {
        let f = fields(b, Self::SIZE)?;
        Ok(Self {
            ina: f.bytes(0),
            ina_online: f.bytes(4),
            port_online: f.u16(8),
            mac: f.bytes(0xA),
            online: f.bytes(0x10),
        })
    }

    /// Writes the record. A title copies the Ethernet address from +0xA
    /// and the IP address from +0.
    pub fn write(&self, out: &mut [u8]) -> Result<()> {
        let o = room(out, Self::SIZE)?;
        o[0..4].copy_from_slice(&self.ina);
        o[4..8].copy_from_slice(&self.ina_online);
        o[8..0xA].copy_from_slice(&self.port_online.to_be_bytes());
        o[0xA..0x10].copy_from_slice(&self.mac);
        o[0x10..0x24].copy_from_slice(&self.online);
        Ok(())
    }
}

/// A session record (XSESSION_INFO): the session id, the host's address
/// and the session key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionInfo {
    pub id: [u8; 8],
    pub host: XnAddr,
    pub key: [u8; 16],
}

impl SessionInfo {
    pub const SIZE: usize = 0x3C;

    pub fn read(b: &[u8]) -> Result<Self> {
        let f = fields(b, Self::SIZE)?;
        Ok(Self {
            id: f.bytes(0),
            host: XnAddr::read(&b[8..])?,
            key: f.bytes(0x2C),
        })
    }

    /// Writes the record. A title passes the id to the QoS listener and
    /// to the address conversion, and the whole record to joiners.
    pub fn write(&self, out: &mut [u8]) -> Result<()> {
        let o = room(out, Self::SIZE)?;
        o[0..8].copy_from_slice(&self.id);
        self.host.write(&mut o[8..0x2C])?;
        o[0x2C..0x3C].copy_from_slice(&self.key);
        Ok(())
    }
}

/// One search result (XSESSION_SEARCHRESULT).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SearchResult {
    pub info: SessionInfo,
    pub open_public: u32,
    pub open_private: u32,
    pub filled_public: u32,
    pub filled_private: u32,
    pub property_count: u32,
    pub context_count: u32,
    /// Guest address of `property_count` records of [`PROPERTY_SIZE`].
    pub properties: u32,
    /// Guest address of `context_count` records of [`CONTEXT_SIZE`].
    pub contexts: u32,
}

impl SearchResult {
    pub const SIZE: usize = 0x5C;

    /// Writes the record. A title reads every field: the slot counts, and
    /// every property and context into its session attributes.
    pub fn write(&self, out: &mut [u8]) -> Result<()> {
        at_most("property count", self.property_count, MAX_ITEMS)?;
        at_most("context count", self.context_count, MAX_ITEMS)?;
        let o = room(out, Self::SIZE)?;
        self.info.write(&mut o[..0x3C])?;
        let words = [
            self.open_public,
            self.open_private,
            self.filled_public,
            self.filled_private,
            self.property_count,
            self.context_count,
            self.properties,
            self.contexts,
        ];
        for (i, w) in words.iter().enumerate() {
            o[0x3C + 4 * i..0x40 + 4 * i].copy_from_slice(&w.to_be_bytes());
        }
        Ok(())
    }
}

/// Writes the search results header: the result count and the guest
/// address of the first result. A title uses at most its own maximum.
pub fn write_search_header(out: &mut [u8], count: u32, results: u32) -> Result<()> {
    at_most("result count", count, MAX_SEARCH_RESULTS)?;
    let o = room(out, 8)?;
    o[0..4].copy_from_slice(&count.to_be_bytes());
    o[4..8].copy_from_slice(&results.to_be_bytes());
    Ok(())
}

/// Session details (XSESSION_LOCAL_DETAILS), the answer to get details.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionDetails {
    pub host_user: u32,
    pub game_type: u32,
    pub game_mode: u32,
    pub flags: u32,
    pub max_public: u32,
    pub max_private: u32,
    pub open_public: u32,
    pub open_private: u32,
    pub members: u32,
    pub returned_members: u32,
    /// 0 is the lobby; a title refuses a game mode change outside it.
    pub state: u32,
    pub nonce: u64,
    pub info: SessionInfo,
    pub arbitration_id: [u8; 8],
    pub member_list: u32,
}

impl SessionDetails {
    /// Also the smallest buffer a get details accepts.
    pub const SIZE: usize = 0x80;

    pub fn write(&self, out: &mut [u8]) -> Result<()> {
        let o = room(out, Self::SIZE)?;
        o.fill(0);
        let words = [
            self.host_user,
            self.game_type,
            self.game_mode,
            self.flags,
            self.max_public,
            self.max_private,
            self.open_public,
            self.open_private,
            self.members,
            self.returned_members,
            self.state,
        ];
        for (i, w) in words.iter().enumerate() {
            o[4 * i..4 * i + 4].copy_from_slice(&w.to_be_bytes());
        }
        // +0x2C is padding: the nonce is 8-byte aligned.
        o[0x30..0x38].copy_from_slice(&self.nonce.to_be_bytes());
        self.info.write(&mut o[0x38..0x74])?;
        o[0x74..0x7C].copy_from_slice(&self.arbitration_id);
        o[0x7C..0x80].copy_from_slice(&self.member_list.to_be_bytes());
        Ok(())
    }
}

/// QoS info flags (XNQOSINFO): the probe is done, and the target was
/// reached and sent its data.
pub const QOS_COMPLETE: u8 = 0x01;
pub const QOS_TARGET_CONTACTED: u8 = 0x02;
pub const QOS_DATA_RECEIVED: u8 = 0x08;

/// The answer to a QoS lookup of one target (XNQOS with one XNQOSINFO).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QosAnswer {
    pub flags: u8,
    pub data_size: u16,
    /// Guest address of the data the host gave its QoS listener.
    pub data: u32,
    pub rtt_min_ms: u16,
    pub rtt_median_ms: u16,
    pub up_bits_per_s: u32,
    pub down_bits_per_s: u32,
}

impl QosAnswer {
    pub const SIZE: usize = 0x20;

    /// Writes a finished answer (count 1, none pending). A title waits
    /// for pending (+4) to be 0, needs a count (+0) of at least 1, and
    /// reads the data size (+0xE) and data pointer (+0x10) only.
    pub fn write(&self, out: &mut [u8]) -> Result<()> {
        let o = room(out, Self::SIZE)?;
        o.fill(0);
        o[0..4].copy_from_slice(&1u32.to_be_bytes());
        o[8] = self.flags;
        o[0xE..0x10].copy_from_slice(&self.data_size.to_be_bytes());
        o[0x10..0x14].copy_from_slice(&self.data.to_be_bytes());
        o[0x14..0x16].copy_from_slice(&self.rtt_min_ms.to_be_bytes());
        o[0x16..0x18].copy_from_slice(&self.rtt_median_ms.to_be_bytes());
        o[0x18..0x1C].copy_from_slice(&self.up_bits_per_s.to_be_bytes());
        o[0x1C..0x20].copy_from_slice(&self.down_bits_per_s.to_be_bytes());
        Ok(())
    }
}

/// A socket address (sockaddr_in): family, port, IPv4 address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketAddr {
    pub family: u16,
    pub port: u16,
    pub addr: [u8; 4],
}

impl SocketAddr {
    pub const SIZE: usize = 8;

    pub fn read(b: &[u8]) -> Result<Self> {
        let f = fields(b, Self::SIZE)?;
        Ok(Self {
            family: f.u16(0),
            port: f.u16(2),
            addr: f.bytes(4),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record of big-endian words.
    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|x| x.to_be_bytes()).collect()
    }

    #[test]
    fn message_numbers_round_trip_and_other_apps_are_unknown() {
        for &(n, m, size) in &MESSAGES {
            assert_eq!(Message::from_number(APP_SESSIONS, n), Some(m));
            assert_eq!(m.number(), n);
            assert_eq!(m.record_size(), size);
        }
        assert_eq!(Message::from_number(0xFC, 0xB_0010), None);
        assert_eq!(Message::from_number(APP_SESSIONS, 0xB_0009), None);
    }

    #[test]
    fn session_create_decodes_and_checks_its_pointers() {
        let rec = words(&[0x40, 0x21, 16, 0, 0, 0x7000_0000, 0x7000_0100]);
        let want = SessionCreate {
            session: 0x40,
            flags: 0x21,
            public_slots: 16,
            private_slots: 0,
            user: 0,
            info: 0x7000_0000,
            nonce: 0x7000_0100,
        };
        assert_eq!(
            decode(Message::SessionCreate, &rec),
            Ok(Record::Create(want))
        );
        let no_info = words(&[0x40, 0x21, 16, 0, 0, 0, 0x7000_0100]);
        assert_eq!(
            decode(Message::SessionCreate, &no_info),
            Err(RecordError::BadPointer("session info"))
        );
        let bad_user = words(&[0x40, 0x21, 16, 0, 4, 0x7000_0000, 0x7000_0100]);
        assert!(matches!(
            decode(Message::SessionCreate, &bad_user),
            Err(RecordError::TooLarge { .. })
        ));
        // The record must hold all seven words.
        assert_eq!(
            decode(Message::SessionCreate, &rec[..0x18]),
            Err(RecordError::Short {
                need: 0x1C,
                have: 0x18
            })
        );
    }

    #[test]
    fn join_takes_one_member_list() {
        let local = words(&[0x40, 1, 0, 0x7000_0000, 0x7000_0010]);
        let Ok(Record::Members(m)) = decode(Message::SessionJoin, &local) else {
            panic!("join refused");
        };
        assert!(!m.remote());
        let remote = words(&[0x40, 2, 0x7000_0000, 0, 0x7000_0010]);
        let Ok(Record::Members(m)) = decode(Message::SessionLeave, &remote) else {
            panic!("leave refused");
        };
        assert!(m.remote());
        for bad in [
            words(&[0x40, 1, 0, 0, 0]),
            words(&[0x40, 1, 0x7000_0000, 0x7000_0010, 0]),
        ] {
            assert_eq!(
                decode(Message::SessionJoin, &bad),
                Err(RecordError::BadPointer("member list"))
            );
        }
        for count in [0, MAX_MEMBERS + 1] {
            let r = words(&[0x40, count, 0, 0x7000_0000, 0]);
            assert!(decode(Message::SessionJoin, &r).is_err(), "{count}");
        }
    }

    #[test]
    fn search_decodes_its_half_words_and_bounds() {
        let mut rec = words(&[1, 0, 8, 0x0002_0003, 0x7000_0000, 0x7000_0100]);
        rec.extend(words(&[search_buffer_size(8).unwrap(), 0x7100_0000, 1]));
        let Ok(Record::Search(s)) = decode(Message::SessionSearch, &rec) else {
            panic!("search refused");
        };
        assert_eq!((s.property_count, s.context_count), (2, 3));
        assert_eq!(s.buffer_size, 8 + 8 * 1326);
        // Contexts announced with no pointer.
        let mut no_ctx = words(&[1, 0, 8, 0x0000_0003, 0, 0]);
        no_ctx.extend(words(&[0x100, 0x7100_0000, 1]));
        assert_eq!(
            decode(Message::SessionSearch, &no_ctx),
            Err(RecordError::BadPointer("contexts"))
        );
        assert!(search_buffer_size(MAX_SEARCH_RESULTS + 1).is_err());
    }

    #[test]
    fn pointer_ranges_must_not_wrap() {
        assert_eq!(pointer("p", 0x8000_0000, 0x10), Ok(0x8000_0000));
        assert!(pointer("p", 0, 4).is_err());
        assert!(pointer("p", 0xFFFF_FFF0, 0x20).is_err());
        // Arbitration results sized past the end of the address space.
        let mut rec = words(&[0x40, 0, 0, 1, 300]);
        rec.extend(words(&[0x100, 0xFFFF_FFF0, 0]));
        assert_eq!(
            decode(Message::ArbitrationRegister, &rec),
            Err(RecordError::BadPointer("arbitration results"))
        );
    }

    #[test]
    fn small_records_decode() {
        let ctx = words(&[0, 0, 0, 0, 0x800A, 1]);
        assert_eq!(
            decode(Message::UserSetContext, &ctx),
            Ok(Record::Context(UserContext {
                user: 0,
                id: 0x800A,
                value: 1
            }))
        );
        let stats = words(&[0x40, 0, 0x0009_0000, 1, 1, 0x7000_0000]);
        let Ok(Record::WriteStats(w)) = decode(Message::WriteStats, &stats) else {
            panic!("write stats refused");
        };
        assert_eq!((w.xuid, w.view_count), (0x0009_0000_0000_0001, 1));
        let prop = words(&[
            0,
            0,
            0,
            0,
            0x4000_8109,
            MAX_PROPERTY_SIZE + 1,
            0x7000_0000,
            0,
        ]);
        assert!(decode(Message::UserSetProperty, &prop).is_err());
        let details = words(&[0x40, 0x7000_0000, 0x7000_0010, 0, 0, 0]);
        assert!(decode(Message::SessionDetails, &details).is_ok());
    }

    #[test]
    fn read_stats_size_follows_the_system_formula() {
        // One player, two specs of 3 and 1 columns.
        assert_eq!(read_stats_size(1, &[3, 1]), Ok(8 + 68 * 2 + 3 * 28 + 28));
        assert_eq!(read_stats_size(0, &[]), Ok(8));
        assert!(read_stats_size(MAX_MEMBERS + 1, &[1]).is_err());
    }

    fn sample_info() -> SessionInfo {
        SessionInfo {
            id: [1, 2, 3, 4, 5, 6, 7, 8],
            host: XnAddr {
                ina: [192, 168, 1, 2],
                ina_online: [0; 4],
                port_online: 1000,
                mac: [0xA, 0xB, 0xC, 0xD, 0xE, 0xF],
                online: [0x11; 20],
            },
            key: [0x22; 16],
        }
    }

    #[test]
    fn session_info_round_trips_at_its_offsets() {
        let info = sample_info();
        let mut b = [0u8; SessionInfo::SIZE];
        info.write(&mut b).unwrap();
        assert_eq!(&b[8..12], &[192, 168, 1, 2]);
        assert_eq!(&b[0x10..0x12], &1000u16.to_be_bytes());
        assert_eq!(&b[0x12..0x18], &[0xA, 0xB, 0xC, 0xD, 0xE, 0xF]);
        assert_eq!(SessionInfo::read(&b), Ok(info));
        assert!(SessionInfo::read(&b[..0x3B]).is_err());
        assert!(info.write(&mut [0u8; 0x3B]).is_err());
    }

    #[test]
    fn search_result_and_header_layout() {
        let r = SearchResult {
            info: sample_info(),
            open_public: 15,
            open_private: 0,
            filled_public: 1,
            filled_private: 0,
            property_count: 2,
            context_count: 3,
            properties: 0x7000_0000,
            contexts: 0x7000_0100,
        };
        let mut b = [0u8; SearchResult::SIZE];
        r.write(&mut b).unwrap();
        assert_eq!(&b[0x3C..0x40], &15u32.to_be_bytes());
        assert_eq!(&b[0x4C..0x50], &2u32.to_be_bytes());
        assert_eq!(&b[0x58..0x5C], &0x7000_0100u32.to_be_bytes());
        let too_many = SearchResult {
            property_count: MAX_ITEMS + 1,
            ..r
        };
        assert!(too_many.write(&mut b).is_err());
        let mut h = [0u8; 8];
        write_search_header(&mut h, 1, 0x7000_0000).unwrap();
        assert_eq!(h, [0, 0, 0, 1, 0x70, 0, 0, 0]);
        assert!(write_search_header(&mut h[..7], 1, 0).is_err());
    }

    #[test]
    fn details_put_the_state_where_the_title_reads_it() {
        let d = SessionDetails {
            state: 2,
            nonce: 0x0102_0304_0506_0708,
            info: sample_info(),
            ..Default::default()
        };
        let mut b = [0xFFu8; SessionDetails::SIZE];
        d.write(&mut b).unwrap();
        assert_eq!(&b[0x28..0x2C], &2u32.to_be_bytes());
        assert_eq!(&b[0x2C..0x30], &[0; 4]);
        assert_eq!(&b[0x30..0x38], &0x0102_0304_0506_0708u64.to_be_bytes());
        assert_eq!(SessionInfo::read(&b[0x38..]), Ok(sample_info()));
    }

    #[test]
    fn qos_answer_has_one_finished_target_with_its_data() {
        let q = QosAnswer {
            flags: QOS_COMPLETE | QOS_TARGET_CONTACTED | QOS_DATA_RECEIVED,
            data_size: 12,
            data: 0x7000_0000,
            ..Default::default()
        };
        let mut b = [0xFFu8; QosAnswer::SIZE];
        q.write(&mut b).unwrap();
        assert_eq!(&b[0..8], &[0, 0, 0, 1, 0, 0, 0, 0]);
        assert_eq!(&b[0xE..0x10], &12u16.to_be_bytes());
        assert_eq!(&b[0x10..0x14], &0x7000_0000u32.to_be_bytes());
    }

    #[test]
    fn socket_address_reads_port_and_address() {
        let b = [0, 2, 0x03, 0xE8, 10, 0, 0, 1];
        assert_eq!(
            SocketAddr::read(&b),
            Ok(SocketAddr {
                family: 2,
                port: 1000,
                addr: [10, 0, 0, 1]
            })
        );
        assert!(SocketAddr::read(&b[..7]).is_err());
    }
}
