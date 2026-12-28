"""
DiskDB Python Client

A comprehensive client library for DiskDB with support for all data types.
"""

import re
import socket
import json
from typing import Optional, List, Dict, Any, Iterable, Iterator, Tuple, Union, Set as TypeSet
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
    
    def set(self, key: str, value: str, ex: Optional[int] = None, px: Optional[int] = None,
            exat: Optional[int] = None, pxat: Optional[int] = None, keepttl: bool = False,
            nx: bool = False, xx: bool = False, get: bool = False) -> Union[bool, Optional[str]]:
        """
        Set key to hold the string value.
        
        Args:
            key: The key
            value: The value to set
            ex: Time to live in seconds
            px: Time to live in milliseconds
            exat: Time of expiry in Unix seconds
            pxat: Time of expiry in Unix milliseconds
            keepttl: Keep the expiry time the key has (without it, and
                without a time, SET removes the expiry time)
            nx: Set only if the key does not exist
            xx: Set only if the key exists
            get: Return the old value instead of True or False
            
        Returns:
            True if the key was set, False if nx or xx kept it from being
            set. With get=True: the old value, or None if there was none.
            
        The expiry options need a database in storage format 2.
        """
        args = ["SET", key, value]
        for name, option in (("EX", ex), ("PX", px), ("EXAT", exat), ("PXAT", pxat)):
            if option is not None:
                args.extend([name, int(option)])
        if keepttl:
            args.append("KEEPTTL")
        if nx:
            args.append("NX")
        if xx:
            args.append("XX")
        if get:
            args.append("GET")
        response = self._execute(*args)
        if get:
            return response
        return response == "OK"
    
    def setex(self, key: str, seconds: int, value: str) -> bool:
        """
        Set key to value with a time to live in seconds.
        
        Returns:
            True if successful
        """
        return self._execute("SETEX", key, int(seconds), value) == "OK"
    
    def psetex(self, key: str, milliseconds: int, value: str) -> bool:
        """
        Set key to value with a time to live in milliseconds.
        
        Returns:
            True if successful
        """
        return self._execute("PSETEX", key, int(milliseconds), value) == "OK"
    
    def getex(self, key: str, ex: Optional[int] = None, px: Optional[int] = None,
              exat: Optional[int] = None, pxat: Optional[int] = None, persist: bool = False) -> Optional[str]:
        """
        Get the value of key and set or remove its expiry time.
        
        Args:
            key: The key
            ex: Time to live in seconds
            px: Time to live in milliseconds
            exat: Time of expiry in Unix seconds
            pxat: Time of expiry in Unix milliseconds
            persist: Remove the expiry time
            
        Returns:
            The value or None if key doesn't exist
        """
        args = ["GETEX", key]
        for name, option in (("EX", ex), ("PX", px), ("EXAT", exat), ("PXAT", pxat)):
            if option is not None:
                args.extend([name, int(option)])
        if persist:
            args.append("PERSIST")
        return self._execute(*args)
    
    def getdel(self, key: str) -> Optional[str]:
        """
        Get the value of key and delete the key.
        
        Returns:
            The value or None if key doesn't exist
        """
        return self._execute("GETDEL", key)
    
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
    
    def getrange(self, key: str, start: int, end: int) -> str:
        """
        Return part of a string: the bytes from start to end, inclusive.

        Negative numbers count from the end (-1 is the last byte). A
        missing key gives "". The positions count bytes, not characters,
        and the server refuses a range that begins or ends inside a
        multi-byte UTF-8 character (CommandError).
        """
        return self._execute("GETRANGE", key, start, end)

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
    
    def lindex(self, key: str, index: int) -> Optional[str]:
        """
        Return the element of a list at index (0 is the first, -1 the
        last), or None if the list has no such element.
        """
        return self._execute("LINDEX", key, index)

    def ltrim(self, key: str, start: int, stop: int) -> bool:
        """
        Keep only the elements of a list from index start to stop,
        inclusive, and remove the others. A list left with no element is
        deleted. ltrim(key, 0, 99) keeps the first hundred.
        """
        return self._execute("LTRIM", key, start, stop) == "OK"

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
    
    def hincrby(self, key: str, field: str, amount: int = 1) -> int:
        """
        Add amount to the integer in a hash field and return the new
        value. A hash or field that does not exist counts as 0.

        Raises:
            CommandError: the field holds something that is not an
                integer, or the sum does not fit in 64 bits.
        """
        return int(self._execute("HINCRBY", key, field, amount))

    def hkeys(self, key: str) -> List[str]:
        """Return every field of a hash, in ascending order."""
        return self._execute_array("HKEYS", key)

    def hvals(self, key: str) -> List[str]:
        """Return every value of a hash, in the order of hkeys()."""
        return self._execute_array("HVALS", key)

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
    
    @staticmethod
    def _score_bound(bound: Union[int, float, str]) -> str:
        """A score range's end as the server reads it."""
        if isinstance(bound, str):
            return bound
        if bound == float("inf"):
            return "+inf"
        if bound == float("-inf"):
            return "-inf"
        return repr(bound) if isinstance(bound, float) else str(bound)

    @staticmethod
    def _members(lines: List[str], withscores: bool) -> Union[List[str], List[Tuple[str, float]]]:
        """A reply of members, or of members each followed by its score."""
        if not withscores:
            return lines
        return [(lines[i], float(lines[i + 1])) for i in range(0, len(lines) - 1, 2)]

    def zincrby(self, key: str, amount: float, member: str) -> float:
        """
        Add amount to the score of a member and return the new score. A
        sorted set or member that does not exist counts as 0.
        """
        return float(self._execute("ZINCRBY", key, self._score_bound(amount), member))

    def zrevrange(self, key: str, start: int, stop: int,
                  withscores: bool = False) -> Union[List[str], List[Tuple[str, float]]]:
        """
        Return members by rank counted from the highest score: zrange()
        in reverse. zrevrange(key, 0, 9) is the top ten.
        """
        command = ["ZREVRANGE", key, start, stop]
        if withscores:
            command.append("WITHSCORES")
        return self._members(self._execute_array(*command), withscores)

    def _range_by_score(self, command: List[Any], withscores: bool, offset: Optional[int],
                        count: Optional[int]) -> Union[List[str], List[Tuple[str, float]]]:
        if (offset is None) != (count is None):
            raise ValueError("offset and count must be given together")
        if withscores:
            command.append("WITHSCORES")
        if offset is not None:
            command.extend(["LIMIT", offset, count])
        return self._members(self._execute_array(*command), withscores)

    def zrangebyscore(self, key: str, min: Union[int, float, str], max: Union[int, float, str],
                      withscores: bool = False, offset: Optional[int] = None,
                      count: Optional[int] = None) -> Union[List[str], List[Tuple[str, float]]]:
        """
        Return the members whose score is between min and max, lowest
        score first.

        Args:
            min, max: numbers, float("-inf") / float("inf"), or text as the
                server reads it: "(5" excludes 5, "-inf" and "+inf" are
                open ends.
            withscores: return (member, score) tuples
            offset, count: skip offset of the members selected and return
                at most count of them (a negative count: all that are left)
        """
        command = ["ZRANGEBYSCORE", key, self._score_bound(min), self._score_bound(max)]
        return self._range_by_score(command, withscores, offset, count)

    def zrevrangebyscore(self, key: str, max: Union[int, float, str], min: Union[int, float, str],
                         withscores: bool = False, offset: Optional[int] = None,
                         count: Optional[int] = None) -> Union[List[str], List[Tuple[str, float]]]:
        """
        Return the members whose score is between max and min, highest
        score first. Note the order of the two ends. See zrangebyscore().
        """
        command = ["ZREVRANGEBYSCORE", key, self._score_bound(max), self._score_bound(min)]
        return self._range_by_score(command, withscores, offset, count)

    def zcount(self, key: str, min: Union[int, float, str], max: Union[int, float, str]) -> int:
        """Return the number of members whose score is between min and max."""
        return int(self._execute("ZCOUNT", key, self._score_bound(min), self._score_bound(max)))

    def zrank(self, key: str, member: str) -> Optional[int]:
        """
        Return the rank of a member counted from the lowest score (0 is
        the first), or None if it is not a member.
        """
        response = self._execute("ZRANK", key, member)
        return None if response is None else int(response)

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

    def xrevrange(self, key: str, end: str = "+", start: str = "-", count: Optional[int] = None) -> List[Dict[str, Any]]:
        """
        Return entries of a stream from the greatest ID down: xrange() in
        reverse. Note the order of the two ends. xrevrange(key, count=1)
        is the last entry.

        Returns:
            List of entries as xrange() returns them.
        """
        command = ["XREVRANGE", key, end, start]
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
    
    def unlink(self, *keys: str) -> int:
        """
        Delete keys: the same as delete(). Redis frees the memory of
        unlinked keys in the background; DiskDB has nothing to free
        later, so the two commands do the same work.
        """
        return int(self._execute("UNLINK", *keys))

    # Key Enumeration
    
    def scan(self, cursor: int = 0, match: Optional[str] = None, count: Optional[int] = None,
             _type: Optional[str] = None) -> Tuple[int, List[str]]:
        """
        Look at the next keys of a walk over all keys.
        
        Start with cursor 0 and call again with the cursor each call
        returns, until that cursor is 0. A call looks at up to count keys
        (10 by default) and returns those of them that pass the filters,
        so it may return fewer keys, also none, before the walk is over.
        A key that exists for the whole walk is returned exactly once.
        
        A cursor is good for the server process that issued it: after a
        restart, or once the server has forgotten it, the call raises
        CommandError and the walk starts again from 0.
        
        Args:
            cursor: 0, or the cursor of the previous call
            match: Only keys that match this glob pattern (*, ?, [a-z])
            count: How many keys the call looks at
            _type: Only keys of this type: string, list, set, zset, hash,
                stream or json
            
        Returns:
            (next cursor, keys)
        """
        args = ["SCAN", int(cursor)]
        if match is not None:
            args.extend(["MATCH", match])
        if count is not None:
            args.extend(["COUNT", int(count)])
        if _type is not None:
            args.extend(["TYPE", _type])
        next_cursor, keys = self._execute(*args)
        return int(next_cursor), keys
    
    def scan_iter(self, match: Optional[str] = None, count: Optional[int] = None,
                  _type: Optional[str] = None) -> Iterator[str]:
        """
        Iterate over the keys of the database, a part at a time.
        
        The arguments are those of scan(). Unlike keys() this never asks
        the server for more than count keys at once.
        """
        cursor = 0
        while True:
            cursor, keys = self.scan(cursor, match=match, count=count, _type=_type)
            yield from keys
            if cursor == 0:
                return
    
    def keys(self, pattern: str = "*") -> List[str]:
        """
        Return every key that matches a glob pattern, in one reply.
        
        The server reads every key that can match. It refuses, with
        CommandError, a pattern that matches more keys than its
        DISKDB_KEYS_LIMIT (1,000,000 by default); use scan_iter() for
        those, and for anything that runs often.
        
        Args:
            pattern: Glob pattern (*, ?, [a-z], \\ to escape)
            
        Returns:
            The matching keys, in ascending order
        """
        return self._execute_array("KEYS", pattern)
    
    # Expiry Operations (storage format 2)
    
    def _expire(self, command: str, key: str, when: int, nx: bool, xx: bool, gt: bool, lt: bool) -> bool:
        args = [command, key, int(when)]
        for name, option in (("NX", nx), ("XX", xx), ("GT", gt), ("LT", lt)):
            if option:
                args.append(name)
        return int(self._execute(*args)) == 1
    
    def expire(self, key: str, seconds: int, nx: bool = False, xx: bool = False,
               gt: bool = False, lt: bool = False) -> bool:
        """
        Set the time to live of key, in seconds.
        
        Args:
            key: The key
            seconds: Time to live; zero or less deletes the key
            nx: Only if the key has no expiry time
            xx: Only if the key has an expiry time
            gt: Only if the new expiry time is later than the current one
            lt: Only if the new expiry time is earlier than the current one
            
        Returns:
            True if the time was set, False if the key doesn't exist or
            the condition did not hold
        """
        return self._expire("EXPIRE", key, seconds, nx, xx, gt, lt)
    
    def pexpire(self, key: str, milliseconds: int, nx: bool = False, xx: bool = False,
                gt: bool = False, lt: bool = False) -> bool:
        """Set the time to live of key, in milliseconds. See expire()."""
        return self._expire("PEXPIRE", key, milliseconds, nx, xx, gt, lt)
    
    def expireat(self, key: str, when: int, nx: bool = False, xx: bool = False,
                 gt: bool = False, lt: bool = False) -> bool:
        """Set the time at which key expires, in Unix seconds. See expire()."""
        return self._expire("EXPIREAT", key, when, nx, xx, gt, lt)
    
    def pexpireat(self, key: str, when: int, nx: bool = False, xx: bool = False,
                  gt: bool = False, lt: bool = False) -> bool:
        """Set the time at which key expires, in Unix milliseconds. See expire()."""
        return self._expire("PEXPIREAT", key, when, nx, xx, gt, lt)
    
    def ttl(self, key: str) -> int:
        """
        Time to live of key in seconds.
        
        Returns:
            The seconds left, -1 if the key has no expiry time, -2 if the
            key doesn't exist
        """
        return int(self._execute("TTL", key))
    
    def pttl(self, key: str) -> int:
        """Time to live of key in milliseconds; -1 and -2 as ttl()."""
        return int(self._execute("PTTL", key))
    
    def expiretime(self, key: str) -> int:
        """Time at which key expires, in Unix seconds; -1 and -2 as ttl()."""
        return int(self._execute("EXPIRETIME", key))
    
    def pexpiretime(self, key: str) -> int:
        """Time at which key expires, in Unix milliseconds; -1 and -2 as ttl()."""
        return int(self._execute("PEXPIRETIME", key))
    
    def persist(self, key: str) -> bool:
        """
        Remove the expiry time of key.
        
        Returns:
            True if the key had one
        """
        return int(self._execute("PERSIST", key)) == 1
    
    # Transactions

    def watch(self, *keys: str) -> bool:
        """
        Watch keys until the next transaction() on this connection.

        If any of them is written (by anyone, this connection included)
        before that transaction, the transaction runs nothing and
        transaction() returns None. Needs storage format 2.

        Raises:
            CommandError: with no keys, or in a format-1 database
        """
        return self._execute("WATCH", *keys) == "OK"

    def unwatch(self) -> bool:
        """Forget every key this connection watches."""
        return self._execute("UNWATCH") == "OK"

    def transaction(self, commands: Iterable[Iterable[Any]]) -> Optional[List[Any]]:
        """
        Run several commands as one transaction (MULTI ... EXEC).

        Either every command runs or none does, no other client's command
        runs in between, and all their writes reach the disk in one write.
        The commands are given as argument lists and sent in one round
        trip:

            replies = db.transaction([
                ("DECRBY", "stock", 1),
                ("RPUSH", "orders", "order-17"),
            ])

        Returns:
            The raw reply of each command, in order: str, int, None or
            list, as the server sent it (not converted as the typed
            methods convert theirs). A command that failed while it ran,
            such as one against a key of the wrong type, has a
            CommandError instance in its place; the other commands ran.
            None if a key this connection watches was written since
            watch(): nothing ran, and the caller would read again and
            retry.

        Raises:
            CommandError: a command was refused when it was queued (an
                unknown command, a wrong number of arguments, a command
                not allowed in a transaction). Nothing ran.
        """
        commands = [tuple(command) for command in commands]
        for command in commands:
            if not command:
                raise CommandError("a command of a transaction has no name")
        self._ensure_connected()
        request = [self._encode(("MULTI",))]
        request.extend(self._encode(command) for command in commands)
        request.append(self._encode(("EXEC",)))
        try:
            self.socket.sendall(b"".join(request))
            # Every reply is read, so that the connection stays usable
            # whatever was refused.
            started = self._read_reply()
            queued = [self._read_reply() for _ in commands]
            result = self._read_reply()
        except socket.timeout:
            self.close()
            raise TimeoutError("Operation timed out")
        except socket.error as e:
            self.close()
            raise ConnectionError(f"Connection error: {e}")

        if isinstance(started, CommandError):
            # MULTI was refused: the commands ran one by one, which is
            # not what was asked for. Say so.
            raise started
        for reply in queued:
            if isinstance(reply, CommandError):
                raise reply
        if isinstance(result, CommandError):
            raise result
        return result

    # Aliases for common operations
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