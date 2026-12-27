"""
DiskDB Python Client

A comprehensive client library for DiskDB with support for all data types.
"""

import re
import socket
import json
from typing import Optional, List, Dict, Any, Iterable, Tuple, Union, Set as TypeSet
from contextlib import contextmanager

from .exceptions import (
    ConnectionError, CommandError, TypeMismatchError, TimeoutError, AuthenticationError
)


class DiskDB:
    """
    DiskDB client for Python.
    
    Supports all Redis-compatible operations for:
    - Strings
    - Lists
    - Sets
    - Hashes
    - Sorted Sets
    - JSON
    - Streams
    
    Example:
        db = DiskDB()
        db.set("key", "value")
        value = db.get("key")
    """
    
    def __init__(self, host: str = 'localhost', port: int = 6380, timeout: float = 5.0,
                 unix_socket_path: Optional[str] = None, password: Optional[str] = None):
        """
        Initialize DiskDB client.
        
        Args:
            host: Server hostname (default: localhost)
            port: Server port (default: 6380)
            timeout: Socket timeout in seconds (default: 5.0)
            unix_socket_path: Path of the server's Unix domain socket
                (DISKDB_UNIX_SOCKET). When given, the client connects to it
                instead of TCP and host and port are ignored.
            password: The server's password (DISKDB_PASSWORD). When given,
                the client sends AUTH right after connecting, and again
                after every reconnect. AuthenticationError is raised if the
                server refuses it. The password is sent as it is: use TLS or
                a local connection if the network is not trusted.

        Raises:
            ValueError: the password is empty or contains whitespace or
                control characters, which the protocol cannot carry.
        """
        if password is not None:
            if not isinstance(password, str) or password == "":
                raise ValueError("password must be a non-empty string")
            if any(ch.isspace() or not ch.isprintable() for ch in password):
                raise ValueError("password must not contain whitespace or control characters")
        self._password = password
        self.host = host
        self.port = port
        self.timeout = timeout
        self.unix_socket_path = unix_socket_path
        self.socket = None
        self.buffer = b""
        self.connect()
    
    def connect(self):
        """Connect to DiskDB server."""
        if self.unix_socket_path is not None:
            if not hasattr(socket, "AF_UNIX"):
                raise ConnectionError("Unix domain sockets are not supported on this platform")
            try:
                self.socket = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                self.socket.settimeout(self.timeout)
                self.socket.connect(self.unix_socket_path)
                self.buffer = b""
            except socket.error as e:
                self.close()
                raise ConnectionError(f"Failed to connect to {self.unix_socket_path}: {e}")
            self._authenticate()
            return
        try:
            self.socket = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            self.socket.settimeout(self.timeout)
            self.socket.connect((self.host, self.port))
            self.buffer = b""
        except socket.error as e:
            raise ConnectionError(f"Failed to connect to {self.host}:{self.port}: {e}")
        self._authenticate()

    def _authenticate(self):
        """Send AUTH on a new connection if a password was given."""
        if self._password is None:
            return
        try:
            self._execute("AUTH", self._password)
        except CommandError as e:
            # The connection is of no use without authentication.
            self.close()
            raise AuthenticationError(f"Authentication failed: {e}") from None
        except Exception:
            self.close()
            raise

    @staticmethod
    def _error(error_msg: str) -> CommandError:
        """The exception for an error reply."""
        # "ERR" is the generic code; the message is what matters.
        if error_msg.startswith("ERR "):
            error_msg = error_msg[4:]
        if "WRONGTYPE" in error_msg:
            return TypeMismatchError(error_msg)
        if error_msg.startswith(("NOAUTH", "WRONGPASS")):
            return AuthenticationError(error_msg)
        return CommandError(error_msg)
    
    def close(self):
        """Close connection to server."""
        if self.socket:
            try:
                self.socket.close()
            except:
                pass
            self.socket = None
    
    def _ensure_connected(self):
        """Ensure connection is active."""
        if not self.socket:
            self.connect()
    
    def _fill(self):
        """Receive more data into the buffer."""
        try:
            chunk = self.socket.recv(65536)
        except socket.timeout:
            # Part of a reply may have arrived: the stream is out of step.
            self.close()
            raise TimeoutError("Operation timed out")
        if not chunk:
            self.close()
            raise ConnectionError("Connection closed by server")
        self.buffer += chunk

    def _read_line(self) -> bytes:
        """Read one CRLF-terminated line, without its terminator."""
        while True:
            end = self.buffer.find(b"\r\n")
            if end >= 0:
                line, self.buffer = self.buffer[:end], self.buffer[end + 2:]
                return line
            self._fill()

    def _read_exact(self, length: int) -> bytes:
        """Read exactly `length` bytes followed by CRLF."""
        while len(self.buffer) < length + 2:
            self._fill()
        data, self.buffer = self.buffer[:length], self.buffer[length + 2:]
        return data

    def _read_reply(self):
        """Read one RESP2 reply.

        Returns str for a string, int for an integer, None for a missing
        value and list for an array. An error reply is returned as a
        CommandError instance (not raised), so that an error inside an
        array does not leave the rest of the array unread.
        """
        line = self._read_line()
        if not line:
            self.close()
            raise ConnectionError("Protocol error: empty reply line")
        kind, rest = line[:1], line[1:]
        if kind == b"+":
            return rest.decode()
        if kind == b"-":
            return self._error(rest.decode(errors="replace"))
        if kind == b":":
            return int(rest)
        if kind == b"$":
            length = int(rest)
            if length < 0:
                return None
            return self._read_exact(length).decode()
        if kind == b"*":
            count = int(rest)
            if count < 0:
                return None
            return [self._read_reply() for _ in range(count)]
        self.close()
        raise ConnectionError(f"Protocol error: unexpected reply type {kind!r}")

    @staticmethod
    def _encode(args) -> bytes:
        """Encode a command as a RESP array of bulk strings."""
        parts = [b"*%d\r\n" % len(args)]
        for arg in args:
            data = arg if isinstance(arg, bytes) else str(arg).encode()
            parts.append(b"$%d\r\n%s\r\n" % (len(data), data))
        return b"".join(parts)

    def _execute(self, *args):
        """Send one command and return its reply.

        The command is sent in the Redis wire protocol (RESP2): every
        argument is length-prefixed, so it may contain spaces and line
        breaks, and array replies carry their length.
        """
        self._ensure_connected()

        try:
            self.socket.sendall(self._encode(args))
            reply = self._read_reply()
        except socket.timeout:
            self.close()
            raise TimeoutError("Operation timed out")
        except socket.error as e:
            self.close()
            raise ConnectionError(f"Connection error: {e}")

        if isinstance(reply, CommandError):
            raise reply
        if isinstance(reply, list):
            for item in reply:
                if isinstance(item, CommandError):
                    raise item
        return reply

    def _execute_array(self, *args) -> List[str]:
        """Send a command whose reply is an array."""
        reply = self._execute(*args)
        return [] if reply is None else reply

    # String Operations
    
    def set(self, key: str, value: str) -> bool:
        """
        Set key to hold the string value.
        
        Args:
            key: The key
            value: The value to set
            
        Returns:
            True if successful
        """
        response = self._execute("SET", key, value)
        return response == "OK"
    
    def get(self, key: str) -> Optional[str]:
        """
        Get the value of key.
        
        Args:
            key: The key
            
        Returns:
            The value or None if key doesn't exist
        """
        response = self._execute("GET", key)
        return response
    
    def incr(self, key: str) -> int:
        """
        Increment the integer value of key by 1.
        
        Args:
            key: The key
            
        Returns:
            The value after increment
        """
        response = self._execute("INCR", key)
        return int(response)
    
    def decr(self, key: str) -> int:
        """
        Decrement the integer value of key by 1.
        
        Args:
            key: The key
            
        Returns:
            The value after decrement
        """
        response = self._execute("DECR", key)
        return int(response)
    
    def incrby(self, key: str, increment: int) -> int:
        """
        Increment the integer value of key by the given amount.
        
        Args:
            key: The key
            increment: Amount to increment by
            
        Returns:
            The value after increment
        """
        response = self._execute("INCRBY", key, increment)
        return int(response)
    
    def append(self, key: str, value: str) -> int:
        """
        Append a value to a key.
        
        Args:
            key: The key
            value: The value to append
            
        Returns:
            The length of the string after append
        """
        response = self._execute("APPEND", key, value)
        return int(response)
    
    # List Operations
    
    def lpush(self, key: str, *values: str) -> int:
        """
        Insert values at the head of the list.
        
        Args:
            key: The key
            *values: Values to push
            
        Returns:
            The length of the list after push
        """
        response = self._execute("LPUSH", key, *values)
        return int(response)
    
    def rpush(self, key: str, *values: str) -> int:
        """
        Insert values at the tail of the list.
        
        Args:
            key: The key
            *values: Values to push
            
        Returns:
            The length of the list after push
        """
        response = self._execute("RPUSH", key, *values)
        return int(response)
    
    def lpop(self, key: str) -> Optional[str]:
        """
        Remove and return the first element of the list.
        
        Args:
            key: The key
            
        Returns:
            The popped element or None if list is empty
        """
        response = self._execute("LPOP", key)
        return response
    
    def rpop(self, key: str) -> Optional[str]:
        """
        Remove and return the last element of the list.
        
        Args:
            key: The key
            
        Returns:
            The popped element or None if list is empty
        """
        response = self._execute("RPOP", key)
        return response
    
    def lrange(self, key: str, start: int, stop: int) -> List[str]:
        """
        Return the specified elements of the list.
        
        Args:
            key: The key
            start: Start index (0-based, can be negative)
            stop: Stop index (inclusive, can be negative)
            
        Returns:
            List of elements
        """
        return self._execute_array("LRANGE", key, start, stop)
    
    def llen(self, key: str) -> int:
        """
        Return the length of the list.
        
        Args:
            key: The key
            
        Returns:
            The length of the list
        """
        response = self._execute("LLEN", key)
        return int(response)
    
    # Set Operations
    
    def sadd(self, key: str, *members: str) -> int:
        """
        Add members to a set.
        
        Args:
            key: The key
            *members: Members to add
            
        Returns:
            The number of members added
        """
        response = self._execute("SADD", key, *members)
        return int(response)
    
    def srem(self, key: str, *members: str) -> int:
        """
        Remove members from a set.
        
        Args:
            key: The key
            *members: Members to remove
            
        Returns:
            The number of members removed
        """
        response = self._execute("SREM", key, *members)
        return int(response)
    
    def sismember(self, key: str, member: str) -> bool:
        """
        Check if member is in set.
        
        Args:
            key: The key
            member: The member to check
            
        Returns:
            True if member exists in set
        """
        response = self._execute("SISMEMBER", key, member)
        return response == 1
    
    def smembers(self, key: str) -> TypeSet[str]:
        """
        Return all members of the set.
        
        Args:
            key: The key
            
        Returns:
            Set of all members
        """
        return set(self._execute_array("SMEMBERS", key))
    
    def scard(self, key: str) -> int:
        """
        Return the number of members in set.
        
        Args:
            key: The key
            
        Returns:
            The cardinality (number of members) of the set
        """
        response = self._execute("SCARD", key)
        return int(response)
    
    # Hash Operations
    
    def hset(self, key: str, field: str, value: str) -> int:
        """
        Set field in hash to value.
        
        Args:
            key: The key
            field: The field name
            value: The value
            
        Returns:
            1 if field is new, 0 if field existed
        """
        response = self._execute("HSET", key, field, value)
        return int(response)
    
    def hget(self, key: str, field: str) -> Optional[str]:
        """
        Get the value of field in hash.
        
        Args:
            key: The key
            field: The field name
            
        Returns:
            The value or None if field doesn't exist
        """
        response = self._execute("HGET", key, field)
        return response
    
    def hdel(self, key: str, *fields: str) -> int:
        """
        Delete fields from hash.
        
        Args:
            key: The key
            *fields: Fields to delete
            
        Returns:
            The number of fields removed
        """
        response = self._execute("HDEL", key, *fields)
        return int(response)
    
    def hgetall(self, key: str) -> Dict[str, str]:
        """
        Get all fields and values in hash.
        
        Args:
            key: The key
            
        Returns:
            Dictionary of field-value pairs
        """
        result = {}
        lines = self._execute_array("HGETALL", key)
        
        # Parse field-value pairs
        for i in range(0, len(lines), 2):
            if i + 1 < len(lines):
                result[lines[i]] = lines[i + 1]
        
        return result
    
    def hexists(self, key: str, field: str) -> bool:
        """
        Check if field exists in hash.
        
        Args:
            key: The key
            field: The field name
            
        Returns:
            True if field exists
        """
        response = self._execute("HEXISTS", key, field)
        return response == 1
    
    # Sorted Set Operations
    
    def zadd(self, key: str, mapping: Dict[str, float]) -> int:
        """
        Add members to sorted set with scores.
        
        Args:
            key: The key
            mapping: Dictionary of member:score pairs
            
        Returns:
            The number of members added
        """
        parts = []
        for member, score in mapping.items():
            parts.extend([str(score), member])
        response = self._execute("ZADD", key, *parts)
        return int(response)
    
    def zrem(self, key: str, *members: str) -> int:
        """
        Remove members from sorted set.
        
        Args:
            key: The key
            *members: Members to remove
            
        Returns:
            The number of members removed
        """
        response = self._execute("ZREM", key, *members)
        return int(response)
    
    def zscore(self, key: str, member: str) -> Optional[float]:
        """
        Get the score of member in sorted set.
        
        Args:
            key: The key
            member: The member
            
        Returns:
            The score or None if member doesn't exist
        """
        response = self._execute("ZSCORE", key, member)
        return None if response is None else float(response)
    
    def zrange(self, key: str, start: int, stop: int, withscores: bool = False) -> Union[List[str], List[Tuple[str, float]]]:
        """
        Return range of members in sorted set.
        
        Args:
            key: The key
            start: Start rank (0-based, can be negative)
            stop: Stop rank (inclusive, can be negative)
            withscores: Include scores in result
            
        Returns:
            List of members or list of (member, score) tuples
        """
        command = ["ZRANGE", key, start, stop]
        if withscores:
            command.append("WITHSCORES")

        lines = self._execute_array(*command)
        
        if withscores and len(lines) > 1:
            # Convert to list of tuples
            result = []
            for i in range(0, len(lines), 2):
                if i + 1 < len(lines):
                    result.append((lines[i], float(lines[i + 1])))
            return result
        
        return lines
    
    def zcard(self, key: str) -> int:
        """
        Return the number of members in sorted set.
        
        Args:
            key: The key
            
        Returns:
            The cardinality of the sorted set
        """
        response = self._execute("ZCARD", key)
        return int(response)
    
    # JSON Operations
    
    def json_set(self, key: str, path: str, value: Any) -> bool:
        """
        Set JSON value at path.
        
        Args:
            key: The key
            path: JSON path (use "$" for root)
            value: Python object to store as JSON
            
        Returns:
            True if successful
        """
        json_str = json.dumps(value, separators=(',', ':'))
        response = self._execute("JSON.SET", key, path, json_str)
        return response == "OK"
    
    def json_get(self, key: str, path: str) -> Any:
        """
        Get JSON value at path.
        
        Args:
            key: The key
            path: JSON path (use "$" for root)
            
        Returns:
            Python object parsed from JSON
        """
        response = self._execute("JSON.GET", key, path)
        if response is None:
            return None
        return json.loads(response)
    
    def json_del(self, key: str, path: str) -> int:
        """
        Delete JSON value at path.
        
        Args:
            key: The key
            path: JSON path (use "$" for root)
            
        Returns:
            Number of paths deleted
        """
        response = self._execute("JSON.DEL", key, path)
        return int(response)
    
    # Stream Operations
    
    def xadd(self, key: str, fields: Union[Dict[str, str], Iterable[Tuple[str, str]]], id: str = "*") -> str:
        """
        Add entry to stream.
        
        Args:
            key: The key
            fields: The field-value pairs: a dictionary, or a sequence of
                (field, value) tuples. The server stores the pairs in the
                order given, and a field may be given more than once, which
                only the sequence form can express.
            id: Entry ID: "*" for one generated by the server, "<ms>-*" for
                a generated sequence number within that millisecond, or an
                explicit "<ms>-<seq>" ("<ms>" alone means "<ms>-0"). An
                explicit ID must be greater than the stream's last ID.
            
        Returns:
            The entry ID, always in the form "<ms>-<seq>"

        Raises:
            CommandError: The ID is not a stream ID, is 0-0, or is not
                greater than the stream's last ID
        """
        parts = [id]
        pairs = fields.items() if isinstance(fields, dict) else fields
        for field, value in pairs:
            parts.extend([field, value])
        response = self._execute("XADD", key, *parts)
        return response
    
    def xlen(self, key: str) -> int:
        """
        Return the number of entries in stream.
        
        Args:
            key: The key
            
        Returns:
            The number of entries
        """
        response = self._execute("XLEN", key)
        return int(response)
    
    def xrange(self, key: str, start: str = "-", end: str = "+", count: Optional[int] = None) -> List[Dict[str, Any]]:
        """
        Return range of entries from stream.
        
        Args:
            key: The key
            start: Start ID (use "-" for minimum)
            end: End ID (use "+" for maximum)
            count: Maximum number of entries to return
            
        Returns:
            List of entries, each a dictionary with:
              "id": the entry ID;
              "pairs": the (field, value) tuples exactly as stored, in the
                  order they were added, repeated fields included;
              "fields": the same as a dictionary, in the same order, which
                  keeps only the last value of a field that is repeated.
        """
        command = ["XRANGE", key, start, end]
        if count is not None:
            command.extend(["COUNT", count])

        return self._parse_stream_entries(self._execute_array(*command))

    # An entry ID as the server writes it: "<ms>-<seq>", both decimal.
    _STREAM_ID = re.compile(r"[0-9]+-[0-9]+\Z")

    @classmethod
    def _stream_id(cls, item: str) -> Optional[Tuple[int, int]]:
        """The (ms, seq) of an entry ID, or None if item is not one."""
        if cls._STREAM_ID.match(item) is None:
            return None
        ms, seq = item.split("-")
        return int(ms), int(seq)

    @classmethod
    def _parse_stream_entries(cls, items: List[Any]) -> List[Dict[str, Any]]:
        """
        Turn an XRANGE reply into entries.

        The server sends one array per entry, as Redis does: the ID, then
        an array of its fields and values. Such a reply is read as it is.

        An older server sends one flat array instead: an ID, then
        its field-value pairs, then the next ID. That is split by
        position. The first item is an ID. After it, items are read
        two at a time as a field name and its value, so a value is never
        looked at and may be anything. An item in a field-name position
        starts the next entry when it is an ID ("<ms>-<seq>") greater than
        the ID of the current entry, because the server returns entries in
        ascending ID order.

        One case cannot be told apart: a field whose name is itself an ID
        greater than its entry's ID is read as the start of a new entry.
        """
        if items and isinstance(items[0], list):
            entries = []
            for item in items:
                if not (isinstance(item, list) and len(item) == 2 and isinstance(item[0], str)
                        and isinstance(item[1], list) and len(item[1]) % 2 == 0):
                    raise ConnectionError("Protocol error: an XRANGE entry is not an ID and its field-value pairs")
                flat = item[1]
                pairs = [(flat[n], flat[n + 1]) for n in range(0, len(flat), 2)]
                entries.append({"id": item[0], "fields": dict(pairs), "pairs": pairs})
            return entries

        entries = []
        i = 0
        while i < len(items):
            entry_id = items[i]
            current = cls._stream_id(entry_id)
            pairs = []
            i += 1
            while i + 1 < len(items):
                following = cls._stream_id(items[i])
                if following is not None and (current is None or following > current):
                    break
                pairs.append((items[i], items[i + 1]))
                i += 2
            entries.append({"id": entry_id, "fields": dict(pairs), "pairs": pairs})
            if i + 1 == len(items) and cls._stream_id(items[i]) is None:
                raise ConnectionError("Protocol error: XRANGE reply ends with a field name without a value")
        return entries
    
    # Utility Operations
    
    def type(self, key: str) -> str:
        """
        Return the type of key.
        
        Args:
            key: The key
            
        Returns:
            Type string: string, list, set, zset, hash, json, stream, or none
        """
        response = self._execute("TYPE", key)
        return response
    
    def exists(self, *keys: str) -> int:
        """
        Check if keys exist.
        
        Args:
            *keys: Keys to check
            
        Returns:
            Number of keys that exist
        """
        response = self._execute("EXISTS", *keys)
        return int(response)
    
    def delete(self, *keys: str) -> int:
        """
        Delete keys.
        
        Args:
            *keys: Keys to delete
            
        Returns:
            Number of keys deleted
        """
        response = self._execute("DEL", *keys)
        return int(response)
    
    # Aliases for common operations
    setex = set  # For compatibility
    setnx = set  # For compatibility
    
    # Context manager support
    
    def __enter__(self):
        """Enter context manager."""
        return self
    
    def __exit__(self, exc_type, exc_val, exc_tb):
        """Exit context manager."""
        self.close()
    
    # Pipeline support (simple batching)
    
    @contextmanager
    def pipeline(self):
        """
        Create a pipeline for batching commands.
        
        Note: This is a simple implementation that doesn't provide
        true pipelining but allows for cleaner code organization.
        
        Example:
            with db.pipeline() as pipe:
                pipe.set("key1", "value1")
                pipe.set("key2", "value2")
                pipe.incr("counter")
        """
        yield self