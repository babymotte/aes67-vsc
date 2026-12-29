#!/usr/bin/env python3
"""Log every change of the NMOS status monitors (BCP-008) of a virtual sound card.

Follows the monitors of all senders and receivers over the IS-12 control protocol. NMOS must be enabled.
Needs nothing but Python 3. Stop with Ctrl+C.

    ./nmos-monitor.py                       the VSC on this machine
    ./nmos-monitor.py 192.168.1.10:43567    another one
    ./nmos-monitor.py --log test.log        also write to a file
"""

import argparse
import base64
import json
import os
import socket
import struct
import sys
import time
import urllib.request
from datetime import datetime
from urllib.parse import urlsplit

STATUS = ["Inactive", "Healthy", "PartiallyHealthy", "Unhealthy"]
LINK = {1: "AllUp", 2: "SomeDown", 3: "AllDown"}
SYNC = ["NotUsed", *STATUS[1:]]
COLORS = {1: 32, 2: 33, 3: 31}
RECEIVERS, SENDERS, MEMBERS = 4, 5, (2, 2)


def domains(kind):
    """name: (status, message, transition counter, names of the values), as property ids"""
    receiver = kind == "receiver"
    return {
        "overall": ((3, 1), (3, 2), None, STATUS),
        "link": ((4, 1), (4, 2), (4, 3), LINK),
        "connection" if receiver else "transmission": ((4, 4), (4, 5), (4, 6), STATUS),
        "sync": ((4, 7), (4, 8), (4, 9), SYNC),
        "stream" if receiver else "essence": ((4, 11), (4, 12), (4, 13), STATUS),
    }


SYNC_SOURCE = (4, 10)


class WebSocket:
    """Just enough of RFC 6455 for text messages."""

    def __init__(self, url, timeout):
        parts = urlsplit(url)
        self.timeout = timeout
        self.sock = socket.create_connection((parts.hostname, parts.port or 80), timeout)
        self.buffer = b""
        key = base64.b64encode(os.urandom(16)).decode()
        self.sock.sendall(
            f"GET {parts.path} HTTP/1.1\r\nHost: {parts.netloc}\r\nUpgrade: websocket\r\n"
            f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n".encode()
        )
        while b"\r\n\r\n" not in self.buffer:
            self._read()
        head, self.buffer = self.buffer.split(b"\r\n\r\n", 1)
        if b" 101 " not in head.split(b"\r\n")[0]:
            raise ConnectionError(head.split(b"\r\n")[0].decode(errors="replace"))

    def _read(self):
        data = self.sock.recv(65536)
        if not data:
            raise ConnectionError("connection closed")
        self.buffer += data

    def _send(self, opcode, payload):
        size = len(payload)
        if size < 126:
            head = struct.pack("!BB", 0x80 | opcode, 0x80 | size)
        elif size < 65536:
            head = struct.pack("!BBH", 0x80 | opcode, 0x80 | 126, size)
        else:
            head = struct.pack("!BBQ", 0x80 | opcode, 0x80 | 127, size)
        mask = os.urandom(4)
        self.sock.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))

    def send(self, message):
        self.sock.settimeout(self.timeout)
        self._send(1, json.dumps(message).encode())

    def _frame(self):
        """Take a complete frame out of the buffer, if there is one."""
        if len(self.buffer) < 2:
            return None
        first, size = self.buffer[0], self.buffer[1] & 0x7F
        start = 2
        if size >= 126:
            start = 4 if size == 126 else 10
            if len(self.buffer) < start:
                return None
            size = int.from_bytes(self.buffer[2:start], "big")
        if len(self.buffer) < start + size:
            return None
        payload = self.buffer[start : start + size]
        self.buffer = self.buffer[start + size :]
        return first & 0x80, first & 0x0F, payload

    def receive(self, until):
        """The next message, None if there is none until the given (monotonic) time."""
        message = b""
        while True:
            frame = self._frame()
            if frame is None:
                left = until - time.monotonic()
                if left <= 0 and not message:
                    return None
                self.sock.settimeout(max(left, 0.01))
                try:
                    self._read()
                except TimeoutError:
                    if message:
                        raise ConnectionError("incomplete message") from None
                continue
            final, opcode, payload = frame
            if opcode == 8:
                raise ConnectionError("closed by the VSC")
            if opcode == 9:
                self._send(10, payload)
            elif opcode in (0, 1):
                message += payload
                if final:
                    return json.loads(message)

    def close(self):
        self.sock.close()


class Log:
    def __init__(self, path):
        self.file = open(path, "a", encoding="utf-8") if path else None
        self.color = sys.stdout.isatty() and "NO_COLOR" not in os.environ

    def __call__(self, text, status=None):
        line = f"{datetime.now().isoformat(sep=' ', timespec='milliseconds')}  {text}"
        if self.file:
            print(line, file=self.file, flush=True)
        if self.color and status in COLORS:
            line = f"\033[{COLORS[status]}m{line}\033[0m"
        print(line, flush=True)


class Monitor:
    def __init__(self, oid, kind, name):
        self.oid, self.kind, self.name = oid, kind, name
        self.values = {}
        self.counters = {}

    def status(self, domain):
        ids = domains(self.kind)[domain]
        value = self.values.get(ids[0])
        try:
            return value, ids[3][value]
        except (KeyError, IndexError, TypeError):
            return value, str(value)


class Session:
    """A connection to the device model of a VSC."""

    def __init__(self, host, log, timeout):
        self.base = f"http://{host}/x-nmos/node/v1.3"
        self.log, self.timeout = log, timeout
        self.handle = 0
        self.notifications = []
        self.monitors = {}
        url = self.control_url()
        self.ws = WebSocket(url, timeout)
        log(f"Connected to {url}")

    def http(self, path):
        with urllib.request.urlopen(f"{self.base}/{path}", timeout=self.timeout) as response:
            return json.load(response)

    def control_url(self):
        for device in self.http("devices"):
            for control in device["controls"]:
                if control["type"].startswith("urn:x-nmos:control:ncp/"):
                    # the address that was asked for is known to be reachable
                    path = urlsplit(control["href"]).path
                    return f"ws://{urlsplit(self.base).netloc}{path}"
        raise ConnectionError("the node has no IS-12 control endpoint")

    def request(self, message, answer):
        self.ws.send(message)
        until = time.monotonic() + self.timeout
        while True:
            reply = self.ws.receive(until)
            if reply is None:
                raise ConnectionError(f"no answer within {self.timeout:g} s")
            if reply["messageType"] == 2:
                self.notifications += reply["notifications"]
            elif reply["messageType"] == 5:
                raise ConnectionError(f"rejected: {reply.get('errorMessage')}")
            elif reply["messageType"] == answer:
                return reply

    def commands(self, commands):
        """Carry out [(oid, (level, index), arguments)], returns the results in the same order."""
        first = self.handle + 1
        self.handle += len(commands)
        if not commands:
            return []
        message = {
            "messageType": 0,
            "commands": [
                {
                    "handle": first + i,
                    "oid": oid,
                    "methodId": {"level": method[0], "index": method[1]},
                    "arguments": arguments,
                }
                for i, (oid, method, arguments) in enumerate(commands)
            ],
        }
        results = {}
        for response in self.request(message, 1)["responses"]:
            results[response["handle"]] = response["result"]
        # an object can be gone by now, its value is None then
        return [results.get(first + i, {}).get("value") for i in range(len(commands))]

    def get(self, properties):
        """The values of [(oid, (level, index))]."""
        return self.commands(
            [(oid, (1, 1), {"id": {"level": p[0], "index": p[1]}}) for oid, p in properties]
        )

    def names(self):
        """The IS-04 labels of all senders and receivers by their ids."""
        return {it["id"]: it["label"] for kind in ("senders", "receivers") for it in self.http(kind)}

    def follow_streams(self):
        """Find the monitors, and report those that are new or gone."""
        names = self.names()
        members = self.get([(RECEIVERS, MEMBERS), (SENDERS, MEMBERS)])
        found = {}
        for kind, block in zip(("receiver", "sender"), members):
            for member in block or []:
                # the role is the kind and the id of the stream
                found[member["oid"]] = (kind, member["role"].partition("-")[2])
        oids = list(found)
        self.request(
            {"messageType": 3, "subscriptions": [RECEIVERS, SENDERS, *oids]}, 4
        )
        for oid in [oid for oid in self.monitors if oid not in found]:
            self.log(f"{self.title(self.monitors.pop(oid))} removed")
        touchpoints = self.get([(oid, (1, 7)) for oid in oids])
        for oid, touchpoint in zip(oids, touchpoints):
            resource = touchpoint[0]["resource"]["id"] if touchpoint else None
            kind, stream_id = found[oid]
            name = names.get(resource) or stream_id
            if oid in self.monitors:
                self.monitors[oid].name = name
                continue
            monitor = self.monitors[oid] = Monitor(oid, kind, name)
            properties = [SYNC_SOURCE] + [
                p for ids in domains(monitor.kind).values() for p in ids[:3] if p
            ]
            values = self.get([(oid, p) for p in properties])
            monitor.values = dict(zip(properties, values))
            self.show(monitor)
        self.poll_counters(report=False)

    @staticmethod
    def title(monitor):
        return f"{monitor.kind:<8} {monitor.name}:"

    def show(self, monitor):
        """The whole state of a monitor in one line."""
        parts = []
        for domain, (_, message, _, _) in domains(monitor.kind).items():
            text = f"{domain} {monitor.status(domain)[1]}"
            if domain == "sync":
                text += f" [{monitor.values.get(SYNC_SOURCE)}]"
            if domain != "overall" and monitor.values.get(message):
                text += f' "{monitor.values[message]}"'
            parts.append(text)
        self.log(f"{self.title(monitor)} {', '.join(parts)}", monitor.status("overall")[0])

    def process(self, notifications):
        """Report changes, those of a domain in one line. Returns whether streams came or went."""
        streams_changed = False
        changed = {}
        for notification in notifications:
            oid, data = notification["oid"], notification["eventData"]
            prop = (data["propertyId"]["level"], data["propertyId"]["index"])
            if oid in (RECEIVERS, SENDERS):
                streams_changed |= prop == MEMBERS
            elif oid in self.monitors:
                # what a value was before the first of several changes
                changed.setdefault(oid, {}).setdefault(prop, self.monitors[oid].values.get(prop))
                self.monitors[oid].values[prop] = data["value"]
        for oid, before in changed.items():
            monitor = self.monitors[oid]
            # the cause first, then what it means overall
            for domain, ids in reversed(domains(monitor.kind).items()):
                status, message, count, names = ids
                value, text = monitor.status(domain)
                parts = []
                if status in before and before[status] != value:
                    old = Monitor(oid, monitor.kind, "")
                    old.values = {status: before[status]}
                    parts.append(f"{old.status(domain)[1]} -> {text}")
                if message in before:
                    new = monitor.values[message]
                    parts.append(f'"{new}"' if new else "(message cleared)")
                if count in before:
                    parts.append(f"(transitions: {monitor.values[count]})")
                if domain == "sync" and SYNC_SOURCE in before:
                    parts.append(f"source: {before[SYNC_SOURCE]} -> {monitor.values[SYNC_SOURCE]}")
                if parts:
                    self.log(f"{self.title(monitor)} {domain:<12} {' '.join(parts)}", value)
        return streams_changed

    def poll_counters(self, report=True):
        """Packet counters are not notified about."""
        requests = []
        for monitor in self.monitors.values():
            methods = ((4, 1), (4, 2)) if monitor.kind == "receiver" else ((4, 1),)
            requests += [(monitor, method) for method in methods]
        results = self.commands([(monitor.oid, method, {}) for monitor, method in requests])
        for (monitor, _), counters in zip(requests, results):
            for counter in counters or []:
                name, value = counter["name"], counter["value"]
                old = monitor.counters.get(name, 0)
                monitor.counters[name] = value
                if value != old and not report:
                    self.log(f"{self.title(monitor)} {name}: {value}")
                elif report and value > old:
                    self.log(f"{self.title(monitor)} {name}: +{value - old} ({value} in total)")
                elif report and value < old:
                    self.log(f"{self.title(monitor)} {name}: reset, now {value}")

    def run(self, interval):
        self.follow_streams()
        self.log(f"Watching {len(self.monitors)} monitor(s)")
        poll = time.monotonic() + interval
        while True:
            message = None if self.notifications else self.ws.receive(poll)
            if message and message["messageType"] == 2:
                self.notifications += message["notifications"]
            notifications, self.notifications = self.notifications, []
            if self.process(notifications):
                self.follow_streams()
            if time.monotonic() >= poll:
                # also notices when the VSC does not answer anymore
                self.poll_counters()
                poll = time.monotonic() + interval


def main():
    description, _, usage = __doc__.partition("\n\n")
    parser = argparse.ArgumentParser(
        description=description, epilog=usage, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("host", nargs="?", default="localhost:43567", help="address of the web UI (%(default)s)")
    parser.add_argument("--log", metavar="FILE", help="append everything to this file, too")
    parser.add_argument("--interval", type=float, default=1, metavar="SECONDS",
                        help="how often packet counters are read (%(default)s)")
    parser.add_argument("--timeout", type=float, default=3, metavar="SECONDS",
                        help="how long to wait for answers (%(default)s)")
    args = parser.parse_args()
    host = args.host if ":" in args.host else f"{args.host}:43567"
    log = Log(args.log)
    problem = None
    while True:
        session = None
        try:
            session = Session(host, log, args.timeout)
            problem = None
            session.run(args.interval)
        except (OSError, ValueError) as e:
            # once, not with every attempt to reconnect
            if str(e) != problem:
                log(f"{'Connection lost' if session else f'Cannot connect to {host}'}: {e}; retrying …", 3)
            problem = str(e)
            if session:
                session.ws.close()
                problem = None
        time.sleep(0.5)


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        pass
