//! The Redis adapter of [`CredentialStore`] and [`ReplayStore`] (ADR-0034 B9 and the replay set), for one node or a Redis
//! cluster (the owner's production default, row 338).
//!
//! The key names are `adam_request_verify::keys::KeyPrefixes`'s (`<records>` is the prefix given to `connect`, `<replay>` is the same
//! unless `with_replay_prefix` sets another).
//!
//! | Key | Value |
//! |---|---|
//! | `<records>cert:{<kid hex>}` | the identity provider's sealed record |
//! | `<records>deny:{<sub>}:kid:<kid hex>` | present when the key is revoked (in the person's slot, since 2026-12-01) |
//! | `<records>deny:sub:{<sub>}` | present when the person is blocked |
//! | `<replay>replay:{<sub>}:<id hex>` | `SET NX EX`: one claim, as long as the credential could be replayed |
//! | `<replay>rl:key:{<sub>}:<kid hex>:<window>` | `INCR`, `EXPIRE`: requests of one key in one fixed window |
//! | `<replay>rl:addr:{<bucket>}:<window>` | `INCR`, `EXPIRE`: requests of one address (an IPv6 one as its /64) in one window |
//! | `<replay>rl:acct:{<sub>}:<route>:<window>` | `INCR`, `EXPIRE`: requests of one person on one route in one window (ADR-0077) |
//! | `<replay>ws:key:{<sub>}:<kid hex>` | a sorted set: the key's open WebSocket connections, member the connection id, score the lease's end |
//! | `<replay>ws:sub:{<sub>}` | the same for all of the person's connections |
//!
//! The model gateway keeps keys of its own here too, under its own prefix, through the general methods below: its stored
//! responses (`set_ex`, `push_ex`) and its lease sets (`take_lease`, `renew_lease`, `drop_lease`), a sorted set whose members
//! are leases scored by their end, such as a person's calls in flight.
//!
//! The braces are Redis hash tags: only the text inside decides the slot. A lookup is one pipelined round trip (`GET` and
//! `EXISTS`, both of one `kid`), a claim is one (`SET NX EX`, two `EXISTS` and the key's counter, all of one person), an address
//! count is one (`INCR` and `EXPIRE` of one bucket), so each pipeline stays in one slot on a cluster. A WebSocket ticket's claim is
//! one script ([`OPEN`]) over the same keys and the two connection sets, all in the person's slot, so the caps hold when two
//! replicas race. A counter's name holds its
//! window, so a window needs no reset and a counter that outlives its window is only garbage the `EXPIRE` collects (twice the
//! window's length, so a replica whose clock runs a little behind still finds its key). Each call has a response timeout; a store that does not answer is [`StoreError`] and the edge refuses with 503.

use std::time::Duration;

use async_trait::async_trait;
use redis::aio::{ConnectionManager, ConnectionManagerConfig};

use adam_request_verify::error::StoreError;
use adam_request_verify::keys::KeyPrefixes;
use adam_request_verify::ports::{
    Claim, CredentialStore, KeyHit, Lease, Lookup, Opened, RateStore, ReplayStore, Seat,
    TicketClaim, Window,
};

/// A WebSocket ticket's claim and its seat, atomic (ADR-0068, amended 2026-12-02). Keys: the replay claim, the person's
/// denial, the key's denial, the key's request counter, the key's connection set, the person's connection set. Arguments:
/// the claim's TTL, the counter's TTL, now, the lease's end, the sets' TTL, the key's request limit, the two caps, the
/// connection id. It drops the ended leases, counts, and writes the claim and the seat only when every check passes, so a
/// refused ticket is not spent. Answers `[fresh, sub denied, kid denied, key hits, key connections, person connections,
/// admitted]`.
pub const OPEN: &str = r"
local fresh = redis.call('EXISTS', KEYS[1]) == 0
local sub_denied = redis.call('EXISTS', KEYS[2])
local kid_denied = redis.call('EXISTS', KEYS[3])
local hits = redis.call('INCR', KEYS[4])
redis.call('EXPIRE', KEYS[4], ARGV[2])
redis.call('ZREMRANGEBYSCORE', KEYS[5], '-inf', ARGV[3])
redis.call('ZREMRANGEBYSCORE', KEYS[6], '-inf', ARGV[3])
local on_key = redis.call('ZCARD', KEYS[5])
local on_sub = redis.call('ZCARD', KEYS[6])
local admitted = 0
if fresh and sub_denied == 0 and kid_denied == 0 and hits <= tonumber(ARGV[6])
    and on_key < tonumber(ARGV[7]) and on_sub < tonumber(ARGV[8]) then
  redis.call('SET', KEYS[1], 1, 'EX', ARGV[1])
  redis.call('ZADD', KEYS[5], ARGV[4], ARGV[9])
  redis.call('ZADD', KEYS[6], ARGV[4], ARGV[9])
  redis.call('EXPIRE', KEYS[5], ARGV[5])
  redis.call('EXPIRE', KEYS[6], ARGV[5])
  admitted = 1
end
return {fresh and 1 or 0, sub_denied, kid_denied, hits, on_key, on_sub, admitted}
";

/// Take a lease in a lease set when it holds fewer than a cap, atomic (the model gateway's calls in flight, ADR-AG-0004).
/// Keys: the set. Arguments: now, the lease's end, the set's TTL, the cap, the member. It drops the leases that ended at or
/// before now, counts the rest, and adds the member only under the cap, so two replicas that race cannot both take the last
/// lease. Answers `[leases held before this one, taken]`.
pub const TAKE_LEASE: &str = r"
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', ARGV[1])
local held = redis.call('ZCARD', KEYS[1])
if held < tonumber(ARGV[4]) then
  redis.call('ZADD', KEYS[1], ARGV[2], ARGV[5])
  redis.call('EXPIRE', KEYS[1], ARGV[3])
  return {held, 1}
end
return {held, 0}
";

#[derive(Clone)]
enum Conn {
    Single(ConnectionManager),
    Cluster(redis::cluster_async::ClusterConnection),
}

/// The Redis store.
#[derive(Clone)]
pub struct RedisStore {
    conn: Conn,
    prefixes: KeyPrefixes,
    open: redis::Script,
    take_lease: redis::Script,
}

impl RedisStore {
    /// Connect. `timeout` bounds the connection and every answer. `ca_pem` is the CA of a `rediss://` server under a private
    /// CA. `cluster`: the URL is a seed node of a Redis cluster.
    ///
    /// # Errors
    /// [`StoreError`] when the first connection cannot be made.
    pub async fn connect(
        url: &str,
        prefix: &str,
        timeout: Duration,
        ca_pem: Option<Vec<u8>>,
        cluster: bool,
    ) -> Result<Self, StoreError> {
        let certs = ca_pem.map(|root_cert| redis::TlsCertificates {
            client_tls: None,
            root_cert: Some(root_cert),
        });
        let conn = if cluster {
            let mut builder = redis::cluster::ClusterClientBuilder::new(vec![url.to_owned()])
                .connection_timeout(timeout)
                .response_timeout(timeout);
            if let Some(certs) = certs {
                builder = builder.certs(certs);
            }
            let client = builder.build().map_err(|_| StoreError)?;
            Conn::Cluster(
                tokio::time::timeout(timeout * 3, client.get_async_connection())
                    .await
                    .map_err(|_| StoreError)?
                    .map_err(|_| StoreError)?,
            )
        } else {
            let client = match certs {
                None => redis::Client::open(url),
                Some(certs) => redis::Client::build_with_tls(url, certs),
            }
            .map_err(|_| StoreError)?;
            let config = ConnectionManagerConfig::new()
                .set_connection_timeout(Some(timeout))
                .set_response_timeout(Some(timeout));
            // the manager retries with a back-off of its own; the start does not wait for it
            Conn::Single(
                tokio::time::timeout(
                    timeout * 3,
                    client.get_connection_manager_with_config(config),
                )
                .await
                .map_err(|_| StoreError)?
                .map_err(|_| StoreError)?,
            )
        };
        Ok(Self {
            conn,
            prefixes: KeyPrefixes::new(prefix),
            open: redis::Script::new(OPEN),
            take_lease: redis::Script::new(TAKE_LEASE),
        })
    }

    /// Keep this store's replay claims, rate counters and WebSocket seats under `replay` instead of the records' prefix (the
    /// default), so a verifier writes only its own keys. The records and the deny lists stay under the prefix given to
    /// [`RedisStore::connect`].
    #[must_use]
    pub fn with_replay_prefix(mut self, replay: &str) -> Self {
        self.prefixes = self.prefixes.with_replay(replay);
        self
    }

    /// The two prefixes of the verifier's keys.
    #[must_use]
    pub fn prefixes(&self) -> &KeyPrefixes {
        &self.prefixes
    }

    /// `<records>cert:{<kid hex>}`.
    #[must_use]
    pub fn cert_key(&self, kid: &[u8]) -> String {
        self.prefixes.cert_key(kid)
    }

    /// `<records>deny:{<sub>}:kid:<kid hex>`: a key's revocation, in the person's slot, with their claims and counters.
    #[must_use]
    pub fn deny_kid_key(&self, sub: &str, kid: &[u8]) -> String {
        self.prefixes.deny_kid_key(sub, kid)
    }

    /// `<records>deny:sub:{<sub>}`.
    #[must_use]
    pub fn deny_sub_key(&self, sub: &str) -> String {
        self.prefixes.deny_sub_key(sub)
    }

    /// `<replay>replay:{<sub>}:<id hex>`: in the person's slot, with their denial.
    #[must_use]
    pub fn replay_key(&self, id: &[u8], sub: &str) -> String {
        self.prefixes.replay_key(id, sub)
    }

    /// `<replay>rl:key:{<sub>}:<kid hex>:<window>`: in the person's slot, with their claims.
    #[must_use]
    pub fn key_rate_key(&self, sub: &str, kid: &[u8], window: Window) -> String {
        self.prefixes.key_rate_key(sub, kid, window)
    }

    /// `<replay>rl:addr:{<bucket>}:<window>`.
    #[must_use]
    pub fn address_rate_key(&self, bucket: &str, window: Window) -> String {
        self.prefixes.address_rate_key(bucket, window)
    }

    /// `<replay>rl:acct:{<sub>}:<route>:<window>`: one person's requests on one route, in the person's slot.
    #[must_use]
    pub fn account_rate_key(&self, sub: &str, route: &str, window: Window) -> String {
        self.prefixes.account_rate_key(sub, route, window)
    }

    /// `<replay>ws:key:{<sub>}:<kid hex>`: the key's open WebSocket connections, in the person's slot.
    #[must_use]
    pub fn key_connections_key(&self, sub: &str, kid: &[u8]) -> String {
        self.prefixes.key_connections_key(sub, kid)
    }

    /// `<replay>ws:sub:{<sub>}`: all of the person's open WebSocket connections.
    #[must_use]
    pub fn account_connections_key(&self, sub: &str) -> String {
        self.prefixes.account_connections_key(sub)
    }

    /// `SET key value EX secs`: a value that expires (the model gateway's stored responses).
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn set_ex(&self, key: &str, value: &[u8], secs: u64) -> Result<(), StoreError> {
        let mut set = redis::cmd("SET");
        set.arg(key).arg(value).arg("EX").arg(secs.max(1));
        self.command::<()>(&set).await
    }

    /// `GET key`: the bytes, or `None` when there is no such key.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn get_bytes(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let mut get = redis::cmd("GET");
        get.arg(key);
        self.command(&get).await
    }

    /// `DEL key`: whether the key existed.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn delete(&self, key: &str) -> Result<bool, StoreError> {
        let mut del = redis::cmd("DEL");
        del.arg(key);
        let removed: u64 = self.command(&del).await?;
        Ok(removed > 0)
    }

    /// `RPUSH key value`, then `EXPIRE key secs`: add one entry at the end of a list that expires (the model gateway's
    /// event log of a background response). Only one writer appends to a list, so the two commands need no script.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn push_ex(&self, key: &str, value: &[u8], secs: u64) -> Result<(), StoreError> {
        let mut push = redis::cmd("RPUSH");
        push.arg(key).arg(value);
        self.command::<u64>(&push).await?;
        let mut expire = redis::cmd("EXPIRE");
        expire.arg(key).arg(secs.max(1));
        self.command::<u64>(&expire).await?;
        Ok(())
    }

    /// `LRANGE key from from+limit-1`: up to `limit` entries of a list, from position `from`. A missing list is empty.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn range(
        &self,
        key: &str,
        from: usize,
        limit: usize,
    ) -> Result<Vec<Vec<u8>>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut range = redis::cmd("LRANGE");
        range.arg(key).arg(from).arg(from.saturating_add(limit) - 1);
        self.command(&range).await
    }

    /// `SET key 1 NX PX millis`: a claim that expires. `true` for the one caller that set it (the model gateway's debit
    /// outbox: one replica sends an entry at a time).
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn claim_px(&self, key: &str, millis: u64) -> Result<bool, StoreError> {
        let mut set = redis::cmd("SET");
        set.arg(key).arg(1).arg("NX").arg("PX").arg(millis.max(1));
        let answer: Option<String> = self.command(&set).await?;
        Ok(answer.is_some())
    }

    /// `ZADD key score member`: add a member to a sorted set, or move it to a new score.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn zadd(&self, key: &str, score: i64, member: &str) -> Result<(), StoreError> {
        let mut zadd = redis::cmd("ZADD");
        zadd.arg(key).arg(score).arg(member);
        self.command::<u64>(&zadd).await.map(|_| ())
    }

    /// `ZREM key member`: whether the member was there.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn zrem(&self, key: &str, member: &str) -> Result<bool, StoreError> {
        let mut zrem = redis::cmd("ZREM");
        zrem.arg(key).arg(member);
        let removed: u64 = self.command(&zrem).await?;
        Ok(removed > 0)
    }

    /// `ZSCORE key member` as a whole number, or `None` when the member is not there.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn zscore(&self, key: &str, member: &str) -> Result<Option<i64>, StoreError> {
        let mut zscore = redis::cmd("ZSCORE");
        zscore.arg(key).arg(member);
        let score: Option<f64> = self.command(&zscore).await?;
        // The callers' scores are whole numbers well inside an f64's exact range (Unix milliseconds).
        #[allow(clippy::cast_possible_truncation)]
        Ok(score.map(|s| s as i64))
    }

    /// `ZRANGEBYSCORE key -inf max LIMIT 0 limit`: up to `limit` members scored at most `max`, the lowest first.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn zrange_to(
        &self,
        key: &str,
        max: i64,
        limit: usize,
    ) -> Result<Vec<String>, StoreError> {
        let mut range = redis::cmd("ZRANGEBYSCORE");
        range
            .arg(key)
            .arg("-inf")
            .arg(max)
            .arg("LIMIT")
            .arg(0)
            .arg(limit);
        self.command(&range).await
    }

    /// `ZRANGE key 0 -1`: every member of a sorted set, the lowest score first.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn zmembers(&self, key: &str) -> Result<Vec<String>, StoreError> {
        let mut range = redis::cmd("ZRANGE");
        range.arg(key).arg(0).arg(-1);
        self.command(&range).await
    }

    /// `TTL key`: seconds left, `-1` for a key that never expires, `-2` for no such key.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn ttl(&self, key: &str) -> Result<i64, StoreError> {
        let mut ttl = redis::cmd("TTL");
        ttl.arg(key);
        self.command(&ttl).await
    }

    /// Every key that matches the glob `pattern`, found with `SCAN` (never `KEYS`, which blocks the server). On a Redis
    /// cluster every primary is scanned, one after the other. A key written while the scan runs may or may not be in it.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn scan_keys(&self, pattern: &str) -> Result<Vec<String>, StoreError> {
        let mut keys = Vec::new();
        match &self.conn {
            Conn::Single(c) => {
                let mut conn = c.clone();
                let mut cursor = 0_u64;
                loop {
                    let (next, found) = scan_page(cursor, pattern)
                        .query_async::<(u64, Vec<String>)>(&mut conn)
                        .await
                        .map_err(|_| StoreError)?;
                    keys.extend(found);
                    cursor = next;
                    if cursor == 0 {
                        break;
                    }
                }
            }
            Conn::Cluster(c) => {
                let mut conn = c.clone();
                let nodes: String = redis::cmd("CLUSTER")
                    .arg("NODES")
                    .query_async(&mut conn)
                    .await
                    .map_err(|_| StoreError)?;
                for (host, port) in primaries(&nodes) {
                    let mut cursor = 0_u64;
                    loop {
                        let routing = redis::cluster_routing::RoutingInfo::SingleNode(
                            redis::cluster_routing::SingleNodeRoutingInfo::ByAddress {
                                host: host.clone(),
                                port,
                            },
                        );
                        let value = conn
                            .route_command(scan_page(cursor, pattern), routing)
                            .await
                            .map_err(|_| StoreError)?;
                        let (next, found) =
                            <(u64, Vec<String>) as redis::FromRedisValue>::from_redis_value(value)
                                .map_err(|_| StoreError)?;
                        keys.extend(found);
                        cursor = next;
                        if cursor == 0 {
                            break;
                        }
                    }
                }
            }
        }
        keys.sort_unstable();
        keys.dedup();
        Ok(keys)
    }

    /// Take a lease of `lease.secs` for `member` in the lease set `key` when the set holds fewer than `cap` leases that have
    /// not ended, in one atomic round trip ([`TAKE_LEASE`]). The set lives twice a lease after its last write, so a set
    /// nobody writes any more goes too. Answers how many leases the set held before this one, and whether it was taken.
    ///
    /// # Errors
    /// [`StoreError`]. The caller then refuses (fail closed).
    pub async fn take_lease(
        &self,
        key: &str,
        member: &str,
        lease: Lease,
        cap: u64,
    ) -> Result<(u64, bool), StoreError> {
        let mut invocation = self.take_lease.prepare_invoke();
        invocation
            .key(key)
            .arg(lease.now)
            .arg(lease.until)
            .arg(sets_ttl(lease))
            .arg(cap)
            .arg(member);
        self.script(&invocation).await
    }

    /// Move `member`'s lease in `key` to `lease.until`, if it is still there: a lease that ended (or was dropped) is not
    /// taken again past the cap. Answers whether it was still there.
    ///
    /// # Errors
    /// [`StoreError`]. The lease then runs to its end.
    pub async fn renew_lease(
        &self,
        key: &str,
        member: &str,
        lease: Lease,
    ) -> Result<bool, StoreError> {
        let mut pipe = redis::pipe();
        // the ended leases first, so XX cannot bring back one that ended in a set no take has swept yet
        pipe.cmd("ZREMRANGEBYSCORE")
            .arg(key)
            .arg("-inf")
            .arg(lease.now)
            .ignore()
            .cmd("ZADD")
            .arg(key)
            .arg("XX")
            .arg("CH")
            .arg(lease.until)
            .arg(member)
            .ignore()
            .cmd("ZSCORE")
            .arg(key)
            .arg(member)
            .cmd("EXPIRE")
            .arg(key)
            .arg(sets_ttl(lease))
            .ignore();
        let (score,): (Option<f64>,) = self.pipeline(&pipe).await?;
        Ok(score.is_some())
    }

    /// Give `member`'s lease in `key` back.
    ///
    /// # Errors
    /// [`StoreError`]. The lease then frees it at its end.
    pub async fn drop_lease(&self, key: &str, member: &str) -> Result<(), StoreError> {
        let mut zrem = redis::cmd("ZREM");
        zrem.arg(key).arg(member);
        self.command::<u64>(&zrem).await.map(|_| ())
    }

    /// How many leases in `key` have not ended at `now` (a test and an operator read it).
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn leases_held(&self, key: &str, now: i64) -> Result<u64, StoreError> {
        let mut count = redis::cmd("ZCOUNT");
        count.arg(key).arg(format!("({now}")).arg("+inf");
        self.command(&count).await
    }

    /// Run one command, for a test or a provisioning tool that writes the records.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn command<T: redis::FromRedisValue>(
        &self,
        cmd: &redis::Cmd,
    ) -> Result<T, StoreError> {
        match &self.conn {
            Conn::Single(c) => cmd.query_async(&mut c.clone()).await,
            Conn::Cluster(c) => cmd.query_async(&mut c.clone()).await,
        }
        .map_err(|_| StoreError)
    }

    async fn pipeline<T: redis::FromRedisValue>(
        &self,
        pipe: &redis::Pipeline,
    ) -> Result<T, StoreError> {
        match &self.conn {
            Conn::Single(c) => pipe.query_async(&mut c.clone()).await,
            Conn::Cluster(c) => pipe.query_async(&mut c.clone()).await,
        }
        .map_err(|_| StoreError)
    }

    /// Run a script that the caller prepared.
    ///
    /// # Errors
    /// [`StoreError`].
    pub async fn run_script<T: redis::FromRedisValue>(
        &self,
        invocation: &redis::ScriptInvocation<'_>,
    ) -> Result<T, StoreError> {
        self.script(invocation).await
    }

    async fn script<T: redis::FromRedisValue>(
        &self,
        invocation: &redis::ScriptInvocation<'_>,
    ) -> Result<T, StoreError> {
        match &self.conn {
            Conn::Single(c) => invocation.invoke_async(&mut c.clone()).await,
            Conn::Cluster(c) => invocation.invoke_async(&mut c.clone()).await,
        }
        .map_err(|_| StoreError)
    }
}

/// How long the connection sets live after their last write: twice a lease, so every seat in them ends first, even one
/// written by a replica whose clock runs a little ahead.
fn sets_ttl(lease: Lease) -> u64 {
    lease.secs.max(1).saturating_mul(2)
}

#[async_trait]
impl CredentialStore for RedisStore {
    async fn lookup(&self, kid: &[u8]) -> Result<Lookup, StoreError> {
        let mut get = redis::cmd("GET");
        get.arg(self.cert_key(kid));
        let sealed: Option<Vec<u8>> = self.command(&get).await?;
        Ok(Lookup { sealed })
    }

    async fn ping(&self) -> Result<(), StoreError> {
        self.command::<String>(&redis::cmd("PING"))
            .await
            .map(|_| ())
    }
}

#[async_trait]
impl ReplayStore for RedisStore {
    async fn claim(
        &self,
        id: &[u8],
        ttl: Duration,
        sub: &str,
        key: KeyHit<'_>,
    ) -> Result<Claim, StoreError> {
        let rate = self.key_rate_key(sub, key.kid, key.window);
        let mut pipe = redis::pipe();
        pipe.cmd("SET")
            .arg(self.replay_key(id, sub))
            .arg(1)
            .arg("NX")
            .arg("EX")
            .arg(ttl.as_secs().max(1))
            .cmd("EXISTS")
            .arg(self.deny_sub_key(sub))
            .cmd("EXISTS")
            .arg(self.deny_kid_key(sub, key.kid))
            .cmd("INCR")
            .arg(&rate)
            .cmd("EXPIRE")
            .arg(&rate)
            .arg(key.window.secs.saturating_mul(2));
        let (set, sub_denied, kid_denied, hits, _): (Option<String>, bool, bool, u64, i64) =
            self.pipeline(&pipe).await?;
        Ok(Claim {
            fresh: set.is_some(),
            sub_denied,
            kid_denied,
            key_hits: hits,
        })
    }

    async fn denied(&self, sub: &str, kid: &[u8]) -> Result<bool, StoreError> {
        let mut pipe = redis::pipe();
        pipe.cmd("EXISTS")
            .arg(self.deny_sub_key(sub))
            .cmd("EXISTS")
            .arg(self.deny_kid_key(sub, kid));
        let (sub_denied, kid_denied): (bool, bool) = self.pipeline(&pipe).await?;
        Ok(sub_denied || kid_denied)
    }

    async fn claim_connection(&self, t: TicketClaim<'_>) -> Result<Opened, StoreError> {
        let (sub, kid) = (t.seat.sub, t.seat.kid);
        let mut invocation = self.open.prepare_invoke();
        invocation
            .key(self.replay_key(t.id, sub))
            .key(self.deny_sub_key(sub))
            .key(self.deny_kid_key(sub, kid))
            .key(self.key_rate_key(sub, kid, t.window))
            .key(self.key_connections_key(sub, kid))
            .key(self.account_connections_key(sub))
            .arg(t.ttl.as_secs().max(1))
            .arg(t.window.secs.saturating_mul(2))
            .arg(t.lease.now)
            .arg(t.lease.until)
            .arg(sets_ttl(t.lease))
            .arg(t.caps.key_requests)
            .arg(t.caps.key_connections)
            .arg(t.caps.account_connections)
            .arg(hex::encode(t.seat.connection));
        let (fresh, sub_denied, kid_denied, hits, on_key, on_sub, admitted): (
            bool,
            bool,
            bool,
            u64,
            u64,
            u64,
            bool,
        ) = self.script(&invocation).await?;
        Ok(Opened {
            claim: Claim {
                fresh,
                sub_denied,
                kid_denied,
                key_hits: hits,
            },
            key_connections: on_key,
            account_connections: on_sub,
            admitted,
        })
    }

    async fn renew_connection(&self, seat: Seat<'_>, lease: Lease) -> Result<bool, StoreError> {
        let member = hex::encode(seat.connection);
        let (on_key, on_sub) = (
            self.key_connections_key(seat.sub, seat.kid),
            self.account_connections_key(seat.sub),
        );
        let mut pipe = redis::pipe();
        pipe.cmd("EXISTS")
            .arg(self.deny_sub_key(seat.sub))
            .cmd("EXISTS")
            .arg(self.deny_kid_key(seat.sub, seat.kid));
        for set in [&on_key, &on_sub] {
            // drop the ended leases first, so XX cannot bring back a seat whose lease ended in a set no claim has swept yet
            pipe.cmd("ZREMRANGEBYSCORE")
                .arg(set)
                .arg("-inf")
                .arg(lease.now)
                .ignore();
            // XX: a seat that is gone (its lease ended while Redis did not answer) is not taken again past the cap
            pipe.cmd("ZADD")
                .arg(set)
                .arg("XX")
                .arg(lease.until)
                .arg(&member)
                .ignore()
                .cmd("EXPIRE")
                .arg(set)
                .arg(sets_ttl(lease))
                .ignore();
        }
        let (sub_denied, kid_denied): (bool, bool) = self.pipeline(&pipe).await?;
        Ok(sub_denied || kid_denied)
    }

    async fn release_connection(&self, seat: Seat<'_>) -> Result<(), StoreError> {
        let member = hex::encode(seat.connection);
        let mut pipe = redis::pipe();
        pipe.cmd("ZREM")
            .arg(self.key_connections_key(seat.sub, seat.kid))
            .arg(&member)
            .ignore()
            .cmd("ZREM")
            .arg(self.account_connections_key(seat.sub))
            .arg(&member)
            .ignore();
        self.pipeline::<()>(&pipe).await
    }
}

#[async_trait]
impl RateStore for RedisStore {
    async fn hit_address(&self, bucket: &str, window: Window) -> Result<u64, StoreError> {
        let rate = self.address_rate_key(bucket, window);
        let mut pipe = redis::pipe();
        pipe.cmd("INCR")
            .arg(&rate)
            .cmd("EXPIRE")
            .arg(&rate)
            .arg(window.secs.saturating_mul(2));
        let (hits, _): (u64, i64) = self.pipeline(&pipe).await?;
        Ok(hits)
    }

    async fn hit_account(&self, sub: &str, route: &str, window: Window) -> Result<u64, StoreError> {
        let rate = self.account_rate_key(sub, route, window);
        let mut pipe = redis::pipe();
        pipe.cmd("INCR")
            .arg(&rate)
            .cmd("EXPIRE")
            .arg(&rate)
            .arg(window.secs.saturating_mul(2));
        let (hits, _): (u64, i64) = self.pipeline(&pipe).await?;
        Ok(hits)
    }
}

/// One `SCAN` page of `pattern`.
fn scan_page(cursor: u64, pattern: &str) -> redis::Cmd {
    let mut scan = redis::cmd("SCAN");
    scan.arg(cursor)
        .arg("MATCH")
        .arg(pattern)
        .arg("COUNT")
        .arg(500);
    scan
}

/// The `(host, port)` of every primary that `CLUSTER NODES` lists and that is not failing.
fn primaries(nodes: &str) -> Vec<(String, u16)> {
    nodes
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let address = fields.nth(1)?;
            let flags = fields.next()?;
            if !flags.split(',').any(|f| f == "master") || flags.contains("fail") {
                return None;
            }
            // `ip:port@cport[,hostname]`
            let endpoint = address.split(['@', ',']).next()?;
            let (host, port) = endpoint.rsplit_once(':')?;
            Some((host.to_owned(), port.parse().ok()?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::primaries;

    #[test]
    fn the_primaries_are_read_from_cluster_nodes_and_a_failing_one_is_left_out() {
        let nodes = "\
aaa 127.0.0.1:7101@17101 myself,master - 0 0 1 connected 0-5460
bbb 127.0.0.1:7102@17102,node-b.example.invalid master - 0 1 2 connected 5461-10922
ccc 127.0.0.1:7103@17103 master,fail - 0 1 3 disconnected 10923-16383
ddd 127.0.0.1:7104@17104 slave aaa 0 1 1 connected
";
        assert_eq!(
            primaries(nodes),
            [
                ("127.0.0.1".to_owned(), 7101),
                ("127.0.0.1".to_owned(), 7102)
            ]
        );
    }
}
