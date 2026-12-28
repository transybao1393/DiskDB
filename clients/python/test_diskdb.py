#!/usr/bin/env python3
"""
Test suite for DiskDB Python package
"""

import os
import sys
import pytest
import re
from diskdb import DiskDB, DiskDBError, CommandError, TypeMismatchError, AuthenticationError

# A stream entry ID as the server returns it.
STREAM_ID = re.compile(r"[0-9]+-[0-9]+\Z")


def stream_id(text):
    """An entry ID as a (ms, seq) pair, for comparison."""
    ms, seq = text.split("-")
    return int(ms), int(seq)


def entry(entry_id, pairs):
    """A stream entry as xrange() returns it."""
    return {"id": entry_id, "fields": dict(pairs), "pairs": pairs}


# Test if server is running
try:
    test_db = DiskDB()
    test_db.set("test", "test")
    test_db.close()
except:
    print("ERROR: DiskDB server is not running on localhost:6380")
    print("Please start the server with: cargo run --release")
    sys.exit(1)


# Path of the server's Unix socket (the server's DISKDB_UNIX_SOCKET). The
# Unix socket tests are skipped when it is not set.
UNIX_SOCKET_PATH = os.environ.get("DISKDB_TEST_UNIX_SOCKET")


@pytest.mark.skipif(not UNIX_SOCKET_PATH, reason="DISKDB_TEST_UNIX_SOCKET is not set")
class TestDiskDBUnixSocket:
    """Test connecting over a Unix domain socket."""

    def test_round_trip_and_shared_data(self):
        with DiskDB(unix_socket_path=UNIX_SOCKET_PATH) as unix_db:
            unix_db.delete("unix_key", "unix_list")
            assert unix_db.set("unix_key", "unix_value") is True
            assert unix_db.get("unix_key") == "unix_value"
            assert unix_db.rpush("unix_list", "a", "b") == 2
            assert unix_db.lrange("unix_list", 0, -1) == ["a", "b"]

            # The same data is visible over TCP.
            with DiskDB() as tcp_db:
                assert tcp_db.get("unix_key") == "unix_value"
                tcp_db.set("unix_key", "from_tcp")
            assert unix_db.get("unix_key") == "from_tcp"
            unix_db.delete("unix_key", "unix_list")

    def test_missing_socket_raises_connection_error(self):
        with pytest.raises(DiskDBError):
            DiskDB(unix_socket_path=UNIX_SOCKET_PATH + ".missing")


# A second server that requires a password: its port and its password (the
# server's DISKDB_PASSWORD). The tests against it are skipped unless both are
# set. The server on port 6380 used by every other test has no password.
AUTH_PORT = os.environ.get("DISKDB_TEST_AUTH_PORT")
AUTH_PASSWORD = os.environ.get("DISKDB_TEST_PASSWORD")


@pytest.mark.skipif(not (AUTH_PORT and AUTH_PASSWORD),
                    reason="DISKDB_TEST_AUTH_PORT and DISKDB_TEST_PASSWORD are not both set")
class TestDiskDBPassword:
    """Test against a server that requires a password."""

    def test_password_authenticates_the_connection(self):
        with DiskDB(port=int(AUTH_PORT), password=AUTH_PASSWORD) as db:
            db.delete("auth_key")
            assert db.set("auth_key", "auth_value") is True
            assert db.get("auth_key") == "auth_value"
            db.delete("auth_key")

    def test_reconnect_authenticates_again(self):
        db = DiskDB(port=int(AUTH_PORT), password=AUTH_PASSWORD)
        db.close()
        assert db.set("auth_key", "again") is True
        db.delete("auth_key")
        db.close()

    def test_wrong_password_raises(self):
        with pytest.raises(AuthenticationError) as raised:
            DiskDB(port=int(AUTH_PORT), password=AUTH_PASSWORD + "-wrong")
        assert AUTH_PASSWORD not in str(raised.value)

    def test_commands_without_a_password_raise(self):
        with DiskDB(port=int(AUTH_PORT)) as db:
            with pytest.raises(AuthenticationError):
                db.set("auth_key", "never")
            with pytest.raises(AuthenticationError):
                db.lrange("auth_key", 0, -1)
        with DiskDB(port=int(AUTH_PORT), password=AUTH_PASSWORD) as db:
            assert db.get("auth_key") is None


class TestDiskDBPasswordArgument:
    """Password handling that needs no password on the server."""

    def test_password_for_a_server_without_one_raises(self):
        with pytest.raises(AuthenticationError):
            DiskDB(password="not-needed")

    def test_unusable_passwords_are_rejected_before_connecting(self):
        for bad in ["", "two words", "line\nbreak", "tab\tseparated"]:
            with pytest.raises(ValueError):
                DiskDB(port=1, password=bad)

    def test_auth_error_is_a_command_error(self):
        assert issubclass(AuthenticationError, DiskDBError)


class TestDiskDBStrings:
    """Test string operations."""
    
    def setup_method(self):
        self.db = DiskDB()
        self.db.delete("test_key", "counter", "msg")
    
    def teardown_method(self):
        self.db.close()
    
    def test_set_get(self):
        assert self.db.set("test_key", "test_value") is True
        assert self.db.get("test_key") == "test_value"
        assert self.db.get("nonexistent") is None
    
    def test_incr_decr(self):
        self.db.set("counter", "10")
        assert self.db.incr("counter") == 11
        assert self.db.decr("counter") == 10
        assert self.db.incrby("counter", 5) == 15
    
    def test_append(self):
        self.db.set("msg", "Hello")
        length = self.db.append("msg", "World")
        assert length == 10
        assert self.db.get("msg") == "HelloWorld"
    
    def test_expiry(self):
        # Needs a server on a database in storage format 2, the default.
        self.db.delete("test_key")
        assert self.db.ttl("test_key") == -2
        assert self.db.set("test_key", "v") is True
        assert self.db.ttl("test_key") == -1
        assert self.db.expire("test_key", 100) is True
        assert 90 <= self.db.ttl("test_key") <= 100
        assert 90000 <= self.db.pttl("test_key") <= 100000
        assert self.db.expire("test_key", 50, gt=True) is False
        assert self.db.pexpire("test_key", 50000, lt=True) is True
        assert self.db.expire("test_key", 100, nx=True) is False
        assert self.db.persist("test_key") is True
        assert self.db.persist("test_key") is False
        assert self.db.expire("missing_key_for_expiry", 100) is False
        
        assert self.db.set("test_key", "v", ex=100) is True
        assert self.db.set("test_key", "w", keepttl=True) is True
        assert 90 <= self.db.ttl("test_key") <= 100
        assert self.db.set("test_key", "x", px=100000, get=True) == "w"
        assert self.db.set("test_key", "y", nx=True) is False
        assert self.db.set("test_key", "y", xx=True) is True
        assert self.db.ttl("test_key") == -1
        
        at = self.db.pexpiretime("test_key")
        assert at == -1
        assert self.db.expireat("test_key", 4102444800) is True
        assert self.db.expiretime("test_key") == 4102444800
        assert self.db.pexpireat("test_key", 4102444800123) is True
        assert self.db.pexpiretime("test_key") == 4102444800123
        
        assert self.db.setex("test_key", 100, "a value") is True
        assert self.db.getex("test_key") == "a value"
        assert 90 <= self.db.ttl("test_key") <= 100
        assert self.db.getex("test_key", persist=True) == "a value"
        assert self.db.ttl("test_key") == -1
        assert self.db.getex("test_key", px=100000) == "a value"
        assert 0 < self.db.pttl("test_key") <= 100000
        assert self.db.psetex("test_key", 100000, "b") is True
        assert self.db.getdel("test_key") == "b"
        assert self.db.getdel("test_key") is None
        
        # A time that has passed deletes the key.
        self.db.set("test_key", "v")
        assert self.db.expire("test_key", 0) is True
        assert self.db.exists("test_key") == 0
        with pytest.raises(CommandError):
            self.db.set("test_key", "v", ex=0)
    
    def test_a_key_expires(self):
        import time
        assert self.db.set("test_key", "v", px=100) is True
        deadline = time.time() + 30
        while self.db.get("test_key") is not None:
            assert time.time() < deadline, "the key did not expire"
            time.sleep(0.02)
        assert self.db.ttl("test_key") == -2


class TestDiskDBKeyEnumeration:
    """Test scan(), scan_iter() and keys()."""
    
    PREFIX = "scan_test:"
    
    def setup_method(self):
        self.db = DiskDB()
        self.teardown_keys()
        self.names = [f"{self.PREFIX}{i:03d}" for i in range(120)]
        for name in self.names:
            self.db.set(name, "v")
        self.db.sadd(self.PREFIX + "set", "a", "b")
        self.db.hset(self.PREFIX + "hash", "f", "v")
    
    def teardown_keys(self):
        stale = self.db.keys(self.PREFIX + "*")
        if stale:
            self.db.delete(*stale)
    
    def teardown_method(self):
        self.teardown_keys()
        self.db.close()
    
    def test_keys(self):
        everything = sorted(self.names + [self.PREFIX + "hash", self.PREFIX + "set"])
        assert self.db.keys(self.PREFIX + "*") == everything
        assert self.db.keys(self.PREFIX + "00?") == self.names[:10]
        assert self.db.keys(self.PREFIX + "0[0-1][^5]") == [n for n in self.names[:20] if not n.endswith("5")]
        assert self.db.keys(self.PREFIX + "nothing*") == []
        assert self.db.keys(self.PREFIX + "007") == [self.PREFIX + "007"]
    
    def test_scan_walks_every_key_once(self):
        everything = sorted(self.names + [self.PREFIX + "hash", self.PREFIX + "set"])
        for count in (None, 1, 7, 1000):
            cursor, seen, calls = 0, [], 0
            while True:
                cursor, keys = self.db.scan(cursor, match=self.PREFIX + "*", count=count)
                assert isinstance(cursor, int)
                assert len(keys) <= (count or 10)
                seen.extend(keys)
                calls += 1
                if cursor == 0:
                    break
            assert seen == everything
            assert calls == -(-len(everything) // (count or 10))
    
    def test_scan_iter(self):
        assert list(self.db.scan_iter(match=self.PREFIX + "0*", count=13)) == self.names[:100]
        assert list(self.db.scan_iter(match=self.PREFIX + "*", _type="set")) == [self.PREFIX + "set"]
        assert list(self.db.scan_iter(match=self.PREFIX + "*", count=5, _type="hash")) == [self.PREFIX + "hash"]
        assert list(self.db.scan_iter(match=self.PREFIX + "nothing*")) == []
        assert set(self.names) <= set(self.db.scan_iter(count=50))
    
    def test_errors(self):
        with pytest.raises(CommandError, match="invalid cursor"):
            self.db.scan(123456789)
        with pytest.raises(CommandError, match="unknown type name"):
            self.db.scan(0, _type="nosuch")
        with pytest.raises(CommandError, match="syntax error"):
            self.db.scan(0, count=0)
        # The connection is still in step.
        assert self.db.get(self.names[0]) == "v"


class TestDiskDBExactValues:
    """Values, keys and members are stored exactly as given."""

    VALUES = [
        "two words",
        "  leading and trailing  ",
        "double  space",
        "line one\nline two",
        "crlf\r\nline",
        "tab\tseparated",
        "",
        "(nil)",
        "OK",
        "42",
        "ERROR: not an error",
        "h\u00e9llo w\u00f6rld \u2713 \u65e5\u672c\u8a9e",
    ]

    def setup_method(self):
        self.db = DiskDB()
        self.db.delete("exact", "exact list", "exact set", "exact hash", "exact zset", "exact json")

    def teardown_method(self):
        self.db.delete("exact", "exact list", "exact set", "exact hash", "exact zset", "exact json")
        self.db.close()

    def test_string_values_round_trip(self):
        for value in self.VALUES:
            assert self.db.set("exact", value) is True
            assert self.db.get("exact") == value

    def test_append_keeps_whitespace(self):
        self.db.set("exact", "a")
        assert self.db.append("exact", "  b\n") == 5
        assert self.db.get("exact") == "a  b\n"

    def test_keys_with_spaces_and_newlines(self):
        for key in ["exact key with spaces", "exact\nkey"]:
            self.db.delete(key)
            assert self.db.set(key, "v") is True
            assert self.db.get(key) == "v"
            assert self.db.exists(key) == 1
            assert self.db.type(key) == "string"
            assert self.db.delete(key) == 1

    def test_list_items_round_trip(self):
        assert self.db.rpush("exact list", *self.VALUES) == len(self.VALUES)
        assert self.db.lrange("exact list", 0, -1) == self.VALUES
        assert self.db.lpop("exact list") == self.VALUES[0]
        assert self.db.rpop("exact list") == self.VALUES[-1]

    def test_set_members_round_trip(self):
        assert self.db.sadd("exact set", *self.VALUES) == len(self.VALUES)
        assert self.db.smembers("exact set") == set(self.VALUES)
        assert self.db.sismember("exact set", "two words") is True
        assert self.db.sismember("exact set", "two") is False

    def test_hash_fields_and_values_round_trip(self):
        for value in self.VALUES:
            self.db.hset("exact hash", "field " + value, value)
        assert self.db.hgetall("exact hash") == {"field " + value: value for value in self.VALUES}
        assert self.db.hget("exact hash", "field two words") == "two words"

    def test_sorted_set_members_round_trip(self):
        self.db.zadd("exact zset", {"first member": 1, "second\nmember": 2.5})
        assert self.db.zrange("exact zset", 0, -1) == ["first member", "second\nmember"]
        assert self.db.zrange("exact zset", 0, -1, withscores=True) == [("first member", 1.0), ("second\nmember", 2.5)]
        assert self.db.zscore("exact zset", "second\nmember") == 2.5

    def test_json_strings_keep_their_whitespace(self):
        document = {"text": "two  spaces\nand a line break", "list": ["a b", ""]}
        assert self.db.json_set("exact json", "$", document) is True
        assert self.db.json_get("exact json", "$") == document

    def test_a_value_larger_than_the_line_limit(self):
        value = "0123456789abcdef" * (2 * 1024 * 1024 // 16)
        assert self.db.set("exact", value) is True
        assert self.db.get("exact") == value

    def test_array_replies_do_not_wait_for_a_timeout(self):
        import time
        self.db.rpush("exact list", "a", "b", "c")
        self.db.sadd("exact set", "a")
        self.db.hset("exact hash", "f", "v")
        self.db.zadd("exact zset", {"m": 1})
        start = time.monotonic()
        for _ in range(50):
            assert self.db.lrange("exact list", 0, -1) == ["a", "b", "c"]
            assert self.db.smembers("exact set") == {"a"}
            assert self.db.hgetall("exact hash") == {"f": "v"}
            assert self.db.zrange("exact zset", 0, -1) == ["m"]
            assert self.db.lrange("exact missing", 0, -1) == []
        # 250 array replies. Waiting 0.5 seconds for the end of each, as the
        # line protocol required, would take more than two minutes.
        assert time.monotonic() - start < 60

    def test_error_replies_inside_and_after_arrays_keep_the_connection_in_step(self):
        self.db.set("exact", "a string")
        with pytest.raises(TypeMismatchError):
            self.db.lrange("exact", 0, -1)
        assert self.db.get("exact") == "a string"


class TestDiskDBLists:
    """Test list operations."""
    
    def setup_method(self):
        self.db = DiskDB()
        self.db.delete("mylist")
    
    def teardown_method(self):
        self.db.close()
    
    def test_push_pop(self):
        assert self.db.lpush("mylist", "a") == 1
        assert self.db.lpush("mylist", "b", "c") == 3
        assert self.db.rpush("mylist", "d") == 4
        
        assert self.db.lpop("mylist") == "c"
        assert self.db.rpop("mylist") == "d"
        assert self.db.llen("mylist") == 2
    
    def test_lrange(self):
        self.db.rpush("mylist", "1", "2", "3", "4", "5")
        
        assert self.db.lrange("mylist", 0, -1) == ["1", "2", "3", "4", "5"]
        assert self.db.lrange("mylist", 1, 3) == ["2", "3", "4"]
        assert self.db.lrange("mylist", -2, -1) == ["4", "5"]


class TestDiskDBSets:
    """Test set operations."""
    
    def setup_method(self):
        self.db = DiskDB()
        self.db.delete("myset")
    
    def teardown_method(self):
        self.db.close()
    
    def test_add_remove(self):
        assert self.db.sadd("myset", "a") == 1
        assert self.db.sadd("myset", "b", "c") == 2
        assert self.db.sadd("myset", "a") == 0  # Already exists
        
        assert self.db.scard("myset") == 3
        assert self.db.sismember("myset", "a") is True
        assert self.db.sismember("myset", "z") is False
        
        assert self.db.srem("myset", "a") == 1
        assert self.db.scard("myset") == 2
    
    def test_smembers(self):
        self.db.sadd("myset", "apple", "banana", "orange")
        members = self.db.smembers("myset")
        
        assert isinstance(members, set)
        assert len(members) == 3
        assert "apple" in members
        assert "banana" in members
        assert "orange" in members


class TestDiskDBHashes:
    """Test hash operations."""
    
    def setup_method(self):
        self.db = DiskDB()
        self.db.delete("myhash")
    
    def teardown_method(self):
        self.db.close()
    
    def test_hash_operations(self):
        assert self.db.hset("myhash", "field1", "value1") == 1
        assert self.db.hset("myhash", "field2", "value2") == 1
        assert self.db.hset("myhash", "field1", "updated") == 0  # Update
        
        assert self.db.hget("myhash", "field1") == "updated"
        assert self.db.hget("myhash", "nonexistent") is None
        
        assert self.db.hexists("myhash", "field1") is True
        assert self.db.hexists("myhash", "nonexistent") is False
        
        assert self.db.hdel("myhash", "field1") == 1
        assert self.db.hexists("myhash", "field1") is False
    
    def test_hgetall(self):
        self.db.hset("myhash", "name", "Alice")
        self.db.hset("myhash", "age", "30")
        self.db.hset("myhash", "city", "NYC")
        
        all_fields = self.db.hgetall("myhash")
        assert all_fields == {"name": "Alice", "age": "30", "city": "NYC"}


class TestDiskDBSortedSets:
    """Test sorted set operations."""
    
    def setup_method(self):
        self.db = DiskDB()
        self.db.delete("myzset")
    
    def teardown_method(self):
        self.db.close()
    
    def test_sorted_set_operations(self):
        assert self.db.zadd("myzset", {"alice": 100, "bob": 90, "charlie": 95}) == 3
        assert self.db.zcard("myzset") == 3
        
        assert self.db.zscore("myzset", "alice") == 100.0
        assert self.db.zscore("myzset", "unknown") is None
        
        # Range without scores
        members = self.db.zrange("myzset", 0, -1)
        assert members == ["bob", "charlie", "alice"]
        
        # Range with scores
        with_scores = self.db.zrange("myzset", 0, -1, withscores=True)
        assert with_scores == [("bob", 90.0), ("charlie", 95.0), ("alice", 100.0)]
        
        assert self.db.zrem("myzset", "bob") == 1
        assert self.db.zcard("myzset") == 2

    def test_nan_scores_are_refused(self):
        for nan in (float("nan"), -float("nan")):
            with pytest.raises(CommandError, match="value is not a valid float"):
                self.db.zadd("myzset", {"member": nan})
        # One NaN refuses the whole command.
        with pytest.raises(CommandError, match="value is not a valid float"):
            self.db.zadd("myzset", {"a": 1, "member": float("nan")})
        assert self.db.exists("myzset") == 0
        # Infinities are scores.
        assert self.db.zadd("myzset", {"top": float("inf"), "bottom": float("-inf"), "mid": 0}) == 3
        assert self.db.zrange("myzset", 0, -1) == ["bottom", "mid", "top"]
        assert self.db.zscore("myzset", "top") == float("inf")


class TestDiskDBJSON:
    """Test JSON operations."""
    
    def setup_method(self):
        self.db = DiskDB()
        self.db.delete("myjson")
    
    def teardown_method(self):
        self.db.close()
    
    def test_json_operations(self):
        data = {
            "name": "Alice",
            "age": 30,
            "hobbies": ["reading", "coding"],
            "address": {
                "city": "NYC",
                "zip": "10001"
            }
        }
        
        assert self.db.json_set("myjson", "$", data) is True
        
        # Get full document
        retrieved = self.db.json_get("myjson", "$")
        assert retrieved["name"] == "Alice"
        assert retrieved["age"] == 30
        assert retrieved["hobbies"] == ["reading", "coding"]
        
        # Delete and verify
        assert self.db.json_del("myjson", "$") == 1
        assert self.db.json_get("myjson", "$") is None


class TestDiskDBStreams:
    """Test stream operations."""
    
    def setup_method(self):
        self.db = DiskDB()
        self.db.delete("mystream")
    
    def teardown_method(self):
        self.db.close()
    
    def test_stream_operations(self):
        # Add entries
        id1 = self.db.xadd("mystream", {"field1": "value1", "field2": "value2"})
        assert STREAM_ID.match(id1)  # Auto-generated ID
        
        id2 = self.db.xadd("mystream", {"field3": "value3"})
        assert STREAM_ID.match(id2)
        assert stream_id(id2) > stream_id(id1)
        
        # Check length
        assert self.db.xlen("mystream") == 2
        
        # Range query
        entries = self.db.xrange("mystream", "-", "+")
        assert entries == [
            entry(id1, [("field1", "value1"), ("field2", "value2")]),
            entry(id2, [("field3", "value3")]),
        ]

    def test_stream_fields_keep_their_order_and_repeats(self):
        # Not in ascending order, and one field twice: only a sequence of
        # pairs can say that.
        pairs = [("z", "1"), ("a", "2"), ("z", "3"), ("m", "4")]
        assert self.db.xadd("mystream", pairs, id="1-1") == "1-1"
        assert self.db.xadd("mystream", {"z": "1", "a": "2"}, id="1-2") == "1-2"
        entries = self.db.xrange("mystream")
        assert entries[0]["pairs"] == pairs
        # The dictionary keeps the last value of a repeated field.
        assert entries[0]["fields"] == {"z": "3", "a": "2", "m": "4"}
        assert entries[1]["pairs"] == [("z", "1"), ("a", "2")]
        assert list(entries[1]["fields"]) == ["z", "a"]

    def test_explicit_ids_follow_the_redis_rule(self):
        assert self.db.xadd("mystream", {"f": "v"}, id="5") == "5-0"
        assert self.db.xadd("mystream", {"f": "v"}, id="5-*") == "5-1"
        assert self.db.xadd("mystream", {"f": "v"}, id="5-7") == "5-7"
        # Leading zeros are accepted; the canonical form comes back.
        assert self.db.xadd("mystream", {"f": "v"}, id="006-01") == "6-1"
        assert self.db.xadd("mystream", {"f": "v"}, id="10-*") == "10-0"

        for too_small in ("10-0", "9-99", "6", "9-*"):
            with pytest.raises(CommandError, match="equal or smaller than the target stream top item"):
                self.db.xadd("mystream", {"f": "v"}, id=too_small)
        with pytest.raises(CommandError, match="must be greater than 0-0"):
            self.db.xadd("mystream", {"f": "v"}, id="0-0")
        for invalid in ("", "abc", "free form", "5-", "-5", "1-2-3", " 11-1", "18446744073709551616-0"):
            with pytest.raises(CommandError, match="Invalid stream ID"):
                self.db.xadd("mystream", {"f": "v"}, id=invalid)

        # An automatic ID continues from the last one.
        latest = self.db.xadd("mystream", {"f": "v"})
        assert stream_id(latest) > (10, 0)
        assert self.db.xlen("mystream") == 6
        ids = [entry["id"] for entry in self.db.xrange("mystream")]
        assert ids == ["5-0", "5-1", "5-7", "6-1", "10-0", latest]

    def test_the_last_sequence_number_and_the_last_id(self):
        top = "18446744073709551615"
        assert self.db.xadd("mystream", {"f": "v"}, id=f"99999999999999-{top}") == f"99999999999999-{top}"
        # The sequence number is full: the next millisecond is used.
        assert self.db.xadd("mystream", {"f": "v"}) == "100000000000000-0"
        assert self.db.xadd("mystream", {"f": "v"}, id=f"{top}-{top}") == f"{top}-{top}"
        with pytest.raises(CommandError, match="exhausted the last possible ID"):
            self.db.xadd("mystream", {"f": "v"})
        assert self.db.xlen("mystream") == 3

    def test_xrange_bounds(self):
        for entry_id in ("5-0", "5-1", "6-0", "7-3", "10-0"):
            self.db.xadd("mystream", {"n": entry_id}, id=entry_id)
        ids = lambda *args, **kwargs: [entry["id"] for entry in self.db.xrange("mystream", *args, **kwargs)]
        assert ids() == ["5-0", "5-1", "6-0", "7-3", "10-0"]
        # "<ms>" is the whole millisecond; IDs compare as numbers.
        assert ids("5", "5") == ["5-0", "5-1"]
        assert ids("5-1", "7") == ["5-1", "6-0", "7-3"]
        assert ids("7", "10") == ["7-3", "10-0"]
        assert ids("-", "+", count=2) == ["5-0", "5-1"]
        assert ids("-", "+", count=0) == []
        assert ids("11", "+") == []
        for start, end in (("abc", "+"), ("-", ""), ("-", "5-*")):
            with pytest.raises(CommandError, match="Invalid stream ID"):
                self.db.xrange("mystream", start, end)
        # An invalid bound is an error for a missing stream too.
        with pytest.raises(CommandError, match="Invalid stream ID"):
            self.db.xrange("no-such-stream", "abc", "+")
        assert self.db.xrange("no-such-stream") == []

    def test_xrange_splits_entries_exactly(self):
        # Field names and values that the old parser took for entry IDs:
        # anything with a "-" in it.
        awkward = [
            ("1-1", {"user-id": "a-b", "note": "-", "": "", "when": "2026-01-02"}),
            ("1-2", {"id": "1-1", "next": "9-9", "f": "1-3"}),
            # A field named like an ID that is not above its entry's ID.
            ("2-0", {"1-5": "x", "2-0": "2-1", "0-0": "5-5"}),
            ("3-0", {"multi\nline": "two  spaces ", "+": "*"}),
        ]
        for entry_id, fields in awkward:
            assert self.db.xadd("mystream", fields, id=entry_id) == entry_id
        entries = self.db.xrange("mystream")
        assert entries == [entry(entry_id, list(fields.items())) for entry_id, fields in awkward]
        assert self.db.xrange("mystream", "1-2", "2") == [
            entry(entry_id, list(fields.items())) for entry_id, fields in awkward[1:3]
        ]

    def test_stream_reply_parser(self):
        parse = DiskDB._parse_stream_entries
        assert parse([]) == []
        assert parse(["1-0", "a", "b"]) == [entry("1-0", [("a", "b")])]
        assert parse(["1-0", "a", "2-0", "3-0", "c", "d"]) == [
            entry("1-0", [("a", "2-0")]),
            entry("3-0", [("c", "d")]),
        ]
        assert parse(["1-0", "b", "1", "a", "2", "b", "3"]) == [
            {"id": "1-0", "fields": {"b": "3", "a": "2"}, "pairs": [("b", "1"), ("a", "2"), ("b", "3")]},
        ]
        # IDs compare as numbers: 9-0 is below 10-0.
        assert [entry["id"] for entry in parse(["9-0", "a", "b", "10-0", "a", "b"])] == ["9-0", "10-0"]
        assert parse(["10-0", "9-0", "b"]) == [entry("10-0", [("9-0", "b")])]
        with pytest.raises(DiskDBError):
            parse(["1-0", "a", "b", "c"])

    def test_nested_stream_reply_parser(self):
        # What the server sends now: one [id, [field, value, ...]]
        # array per entry. Nothing in it is guessed from what an item
        # looks like.
        parse = DiskDB._parse_stream_entries
        assert parse([["1-0", ["a", "b"]]]) == [entry("1-0", [("a", "b")])]
        assert parse([["1-0", ["9-9", "x", "b", "1", "b", "2"]], ["2-0", []]]) == [
            {"id": "1-0", "fields": {"9-9": "x", "b": "2"}, "pairs": [("9-9", "x"), ("b", "1"), ("b", "2")]},
            entry("2-0", []),
        ]
        for broken in ([["1-0", ["a"]]], [["1-0"]], [["1-0", "a", "b"]], [["1-0", ["a", "b"]], "2-0"]):
            with pytest.raises(DiskDBError):
                parse(broken)

    def test_field_named_like_a_later_id(self):
        # Could not be told from the next entry in the flat reply.
        assert self.db.xadd("mystream", {"9-9": "x"}, id="1-1") == "1-1"
        assert self.db.xadd("mystream", {"k": "v"}, id="2-0") == "2-0"
        assert self.db.xrange("mystream") == [entry("1-1", [("9-9", "x")]), entry("2-0", [("k", "v")])]


class TestDiskDBUtility:
    """Test utility operations."""
    
    def setup_method(self):
        self.db = DiskDB()
        self.db.delete("key1", "key2", "key3")
    
    def teardown_method(self):
        self.db.close()
    
    def test_type_command(self):
        self.db.set("key1", "value")
        self.db.lpush("key2", "item")
        self.db.sadd("key3", "member")
        
        assert self.db.type("key1") == "string"
        assert self.db.type("key2") == "list"
        assert self.db.type("key3") == "set"
        assert self.db.type("nonexistent") == "none"
    
    def test_exists_delete(self):
        self.db.set("key1", "value1")
        self.db.set("key2", "value2")
        
        assert self.db.exists("key1") == 1
        assert self.db.exists("key1", "key2") == 2
        assert self.db.exists("key1", "key2", "nonexistent") == 2
        
        assert self.db.delete("key1") == 1
        assert self.db.exists("key1") == 0
        assert self.db.delete("key2", "nonexistent") == 1

    def test_delete_counts_a_repeated_key_once(self):
        self.db.set("key1", "value1")
        self.db.set("key2", "value2")
        # EXISTS counts every mention of a key, DEL counts each key once.
        assert self.db.exists("key1", "key1") == 2
        assert self.db.delete("key1", "key1") == 1
        assert self.db.delete("key1", "key1") == 0
        self.db.set("key1", "value1")
        assert self.db.delete("key2", "key1", "key2", "nonexistent", "key1") == 2
        assert self.db.exists("key1", "key2") == 0


class TestDiskDBErrors:
    """Test error handling."""
    
    def setup_method(self):
        self.db = DiskDB()
        self.db.delete("mykey")
    
    def teardown_method(self):
        self.db.close()
    
    def test_type_mismatch(self):
        self.db.set("mykey", "string_value")
        
        # Try list operation on string
        with pytest.raises(TypeMismatchError):
            self.db.lpush("mykey", "item")
        
        # Try to increment non-numeric
        self.db.set("mykey", "not_a_number")
        with pytest.raises(DiskDBError):
            self.db.incr("mykey")


class TestDiskDBTransactions:
    """MULTI/EXEC through transaction(), and WATCH."""

    KEYS = ("txn:stock", "txn:orders", "txn:text", "txn:other")

    def setup_method(self):
        self.db = DiskDB()
        self.db.delete(*self.KEYS)

    def teardown_method(self):
        self.db.delete(*self.KEYS)
        self.db.close()

    def test_replies_come_back_in_order(self):
        self.db.set("txn:stock", "5")
        replies = self.db.transaction([
            ("DECRBY", "txn:stock", 1),
            ("RPUSH", "txn:orders", "order 17", "order 18"),
            ("LRANGE", "txn:orders", 0, -1),
            ("GET", "txn:stock"),
            ("GET", "txn:other"),
        ])
        assert replies == [4, 2, ["order 17", "order 18"], "4", None]
        assert self.db.transaction([]) == []

    def test_a_command_that_fails_while_it_runs_leaves_the_others(self):
        self.db.set("txn:text", "abc")
        replies = self.db.transaction([
            ("SET", "txn:stock", "1"),
            ("LPUSH", "txn:text", "x"),
            ("INCR", "txn:stock"),
        ])
        assert replies[0] == "OK"
        assert isinstance(replies[1], TypeMismatchError)
        assert replies[2] == 2
        assert self.db.get("txn:text") == "abc"

    def test_a_command_refused_when_queued_runs_nothing(self):
        with pytest.raises(CommandError):
            self.db.transaction([("SET", "txn:stock", "1"), ("NOSUCHCOMMAND",), ("SET", "txn:other", "1")])
        assert self.db.exists("txn:stock", "txn:other") == 0
        # The connection is out of the transaction and usable.
        assert self.db.set("txn:stock", "2")
        assert self.db.get("txn:stock") == "2"

    def test_watch_makes_the_transaction_run_nothing_after_another_write(self):
        self.db.set("txn:stock", "5")
        other = DiskDB()
        try:
            assert self.db.watch("txn:stock", "txn:other")
            stock = int(self.db.get("txn:stock"))
            other.incr("txn:stock")
            assert self.db.transaction([("SET", "txn:stock", stock - 1)]) is None
            assert self.db.get("txn:stock") == "6"
            # The watch is over: read again and retry.
            assert self.db.watch("txn:stock")
            stock = int(self.db.get("txn:stock"))
            assert self.db.transaction([("SET", "txn:stock", stock - 1)]) == ["OK"]
            assert self.db.get("txn:stock") == "5"
            # unwatch() forgets the keys.
            assert self.db.watch("txn:stock")
            other.incr("txn:stock")
            assert self.db.unwatch()
            assert self.db.transaction([("GET", "txn:stock")]) == ["6"]
        finally:
            other.close()


def test_context_manager():
    """Test context manager support."""
    with DiskDB() as db:
        db.set("test", "value")
        assert db.get("test") == "value"
    
    # Connection should be closed
    # Attempting to use would require reconnection



class TestDiskDBRedisCompatibilityCommands:
    """HINCRBY, HKEYS, HVALS, ZINCRBY, the ranges by score, ZREVRANGE,
    ZCOUNT, ZRANK, LTRIM, LINDEX, UNLINK, GETRANGE and XREVRANGE."""

    KEYS = ("compat:s", "compat:l", "compat:h", "compat:z", "compat:x")

    def setup_method(self):
        self.db = DiskDB()
        self.db.delete(*self.KEYS)

    def teardown_method(self):
        self.db.delete(*self.KEYS)
        self.db.close()

    def test_getrange(self):
        self.db.set("compat:s", "Hello World")
        assert self.db.getrange("compat:s", 0, 4) == "Hello"
        assert self.db.getrange("compat:s", -5, -1) == "World"
        assert self.db.getrange("compat:s", 20, 30) == ""
        assert self.db.getrange("compat:missing", 0, -1) == ""

    def test_lindex_and_ltrim(self):
        self.db.rpush("compat:l", "a", "b", "c", "d", "e")
        assert self.db.lindex("compat:l", 0) == "a"
        assert self.db.lindex("compat:l", -1) == "e"
        assert self.db.lindex("compat:l", 5) is None
        assert self.db.ltrim("compat:l", 1, 3) is True
        assert self.db.lrange("compat:l", 0, -1) == ["b", "c", "d"]
        assert self.db.ltrim("compat:l", 5, 9) is True
        assert self.db.exists("compat:l") == 0

    def test_hincrby_hkeys_hvals(self):
        assert self.db.hincrby("compat:h", "visits") == 1
        assert self.db.hincrby("compat:h", "visits", 41) == 42
        assert self.db.hincrby("compat:h", "balance", -7) == -7
        self.db.hset("compat:h", "name", "ada")
        assert self.db.hkeys("compat:h") == ["balance", "name", "visits"]
        assert self.db.hvals("compat:h") == ["-7", "ada", "42"]
        with pytest.raises(CommandError, match="hash value is not an integer"):
            self.db.hincrby("compat:h", "name", 1)
        self.db.hset("compat:h", "big", str(2**63 - 1))
        with pytest.raises(CommandError, match="increment or decrement would overflow"):
            self.db.hincrby("compat:h", "big", 1)
        assert self.db.hkeys("compat:missing") == []

    def test_sorted_set_ranges(self):
        self.db.zadd("compat:z", {"a": 1, "b": 2, "c": 3, "d": 4})
        assert self.db.zincrby("compat:z", 2.5, "a") == 3.5
        assert self.db.zincrby("compat:z", 1, "new") == 1.0
        # new 1, b 2, c 3, a 3.5, d 4
        assert self.db.zrevrange("compat:z", 0, 1) == ["d", "a"]
        assert self.db.zrevrange("compat:z", 0, 1, withscores=True) == [("d", 4.0), ("a", 3.5)]
        assert self.db.zrangebyscore("compat:z", 2, 3.5) == ["b", "c", "a"]
        assert self.db.zrangebyscore("compat:z", "(2", "(3.5") == ["c"]
        assert self.db.zrangebyscore("compat:z", float("-inf"), float("inf"), withscores=True, offset=1, count=2) == [
            ("b", 2.0), ("c", 3.0)]
        assert self.db.zrevrangebyscore("compat:z", "+inf", "(2", offset=0, count=2) == ["d", "a"]
        assert self.db.zrevrangebyscore("compat:z", 2, 1, withscores=True) == [("b", 2.0), ("new", 1.0)]
        assert self.db.zcount("compat:z", 2, "(4") == 3
        assert self.db.zcount("compat:z", float("-inf"), float("inf")) == 5
        assert self.db.zrank("compat:z", "new") == 0
        assert self.db.zrank("compat:z", "d") == 4
        assert self.db.zrank("compat:z", "nobody") is None
        with pytest.raises(CommandError, match="min or max is not a float"):
            self.db.zrangebyscore("compat:z", "a", "b")
        with pytest.raises(ValueError):
            self.db.zrangebyscore("compat:z", 0, 1, offset=1)

    def test_xrevrange(self):
        for entry_id in ("1-1", "2-1", "3-1"):
            self.db.xadd("compat:x", {"n": entry_id}, id=entry_id)
        assert [e["id"] for e in self.db.xrevrange("compat:x")] == ["3-1", "2-1", "1-1"]
        assert self.db.xrevrange("compat:x", count=1) == [entry("3-1", [("n", "3-1")])]
        assert [e["id"] for e in self.db.xrevrange("compat:x", "2", "1")] == ["2-1", "1-1"]
        assert self.db.xrevrange("compat:missing") == []

    def test_unlink(self):
        self.db.set("compat:s", "x")
        self.db.rpush("compat:l", "x")
        assert self.db.unlink("compat:s", "compat:l", "compat:missing") == 2
        assert self.db.exists("compat:s", "compat:l") == 0


if __name__ == "__main__":
    # Run basic tests if pytest not available
    print("Running basic DiskDB tests...")
    
    db = DiskDB()
    
    # Test strings
    db.set("test", "hello")
    assert db.get("test") == "hello"
    print("✓ String operations")
    
    # Test lists
    db.delete("list")
    db.lpush("list", "a", "b")
    assert db.lrange("list", 0, -1) == ["b", "a"]
    print("✓ List operations")
    
    # Test sets
    db.delete("set")
    db.sadd("set", "x", "y")
    assert db.scard("set") == 2
    print("✓ Set operations")
    
    # Test JSON
    db.delete("json")
    db.json_set("json", "$", {"key": "value"})
    assert db.json_get("json", "$")["key"] == "value"
    print("✓ JSON operations")
    
    db.close()
    print("\nAll basic tests passed!")
    print("\nFor comprehensive testing, install pytest and run: pytest test_diskdb.py")