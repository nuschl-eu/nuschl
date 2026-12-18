#!/usr/bin/env python3
"""Encrypted UDP voice against a stock Mumble server, with TCP fallback.

Runs against a server we start ourselves (loopback by default, or the VM's
fixture via --host). Checks OCB2 interoperability, UDP relay, forced TCP and a
mixed UDP/TCP pair. With --block-udp (VM only, root) it also drops inbound UDP
mid-call and checks fallback to the TCP tunnel and recovery.
"""
import argparse
import socket
from pathlib import Path
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from mumble_client import Client, ReferenceOpus, certificate_pin  # noqa: E402


def wait_transport(client, predicate, message, timeout=20):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if client.transport and predicate(client.transport):
            return client.transport
        try:
            client.wait(lambda event: event["kind"] == "transport", timeout=1.5)
        except AssertionError:
            pass
    raise AssertionError(f"{message}; last transport: {client.transport}")


def udp_audio(stats):
    # The session counts both decrypted audio and UDP ping replies as good.
    return stats["good"] - stats["udp"]["packets"]


def fresh_udp(client):
    previous = client.transport["udp"]["packets"]
    return wait_transport(client, lambda s: s["udp_active"] and s["udp"]["packets"] > previous,
                          "missing fresh UDP ping reply")


def talk(sender, receiver, packets, base, minimum=1):
    for index, packet in enumerate(packets):
        sender.send(kind="voice", sequence=base + index * 2, opus=packet, end=index == len(packets) - 1)
        time.sleep(0.02)

    # Every channel member also hears bursts aimed at the other clients.
    # Match each sequence once, in any arrival order, within this burst.
    pending = {base + index * 2: packet for index, packet in enumerate(packets)}
    deadline = time.monotonic() + 15
    for received in range(minimum):
        try:
            event = receiver.wait(lambda event: event["kind"] == "audio" and event["sender"] == sender.session
                                  and event["sequence"] in pending, timeout=deadline - time.monotonic())
        except AssertionError as error:
            raise AssertionError(
                f"Voice burst {base} delivered {received}/{len(packets)} packets, "
                f"expected at least {minimum}. Sender {sender.transport}, receiver {receiver.transport}"
            ) from error
        expected = pending.pop(event["sequence"])
        assert event["opus"] == expected, event["sequence"]


def join(client, channel):
    client.send(kind="join", channel=channel)
    client.wait(lambda event: event["kind"] == "user" and event["user"]["session"] == client.session
                and event["user"]["channel"] == channel)


def iptables(*arguments):
    # The server may be reached over IPv4 or IPv6 (the VM network uses both).
    for tool in ("iptables", "ip6tables"):
        subprocess.run([tool, *arguments], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path)
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=64738)
    parser.add_argument("--opus-library", type=Path, required=True)
    parser.add_argument("--block-udp", action="store_true")
    parser.add_argument("--netem", action="store_true", help="VM only, root: add delay, jitter and loss with tc")
    args = parser.parse_args()
    reference = ReferenceOpus(args.opus_library)
    packets = reference.encode_tone(10)
    with tempfile.TemporaryDirectory(prefix="nuschl-udp-") as temporary:
        root = Path(temporary)
        pin = certificate_pin(args.binaries, args.host, args.port, root / "probe")
        clients = []
        try:
            alice = Client(args.binaries, args.host, args.port, pin, "UdpAlice", root / "alice")
            bob = Client(args.binaries, args.host, args.port, pin, "UdpBob", root / "bob")
            tcp = Client(args.binaries, args.host, args.port, pin, "TcpCarol", root / "carol", ["--force-tcp"])
            clients = [alice, bob, tcp]
            for client in clients:
                join(client, 1)
            for client in (alice, bob):
                stats = wait_transport(client, lambda s: s["udp_active"], f"{client} never activated UDP")
                assert stats["udp"]["packets"] > 0 and not stats["forced_tcp"]
            alice.unmute()
            bob.unmute()
            tcp.unmute()
            before = udp_audio(bob.transport)
            talk(alice, bob, packets, 0)
            stats = wait_transport(bob, lambda s: udp_audio(s) > before + 3, "voice did not arrive over UDP")
            print(f"UDP relay ok: bob decrypted {udp_audio(stats) - before} datagrams, udp ping {stats['udp']['average_ms']:.1f} ms")
            # The forced-TCP client never activates UDP but still talks both ways.
            assert not tcp.transport.get("udp_active") and tcp.transport.get("forced_tcp", True)
            talk(tcp, alice, packets, 0)
            talk(alice, tcp, packets, 40)
            print("Forced TCP and mixed UDP/TCP relay ok")
            if args.netem:
                # Take a fresh baseline after the mixed UDP/TCP burst. Transport
                # snapshots arrive less often than voice packets.
                baseline = fresh_udp(bob)
                device = subprocess.run(["ip", "-o", "route", "get", socket.gethostbyname(args.host)],
                                        capture_output=True, text=True, check=True).stdout.split(" dev ")[1].split()[0]
                subprocess.run(["tc", "qdisc", "add", "dev", device, "root", "netem", "delay", "40ms", "20ms",
                                "loss", "5%"], check=True)
                try:
                    before = udp_audio(baseline)
                    many = reference.encode_tone(100)
                    minimum = 61
                    talk(alice, bob, many, 400, minimum=minimum)
                    stats = wait_transport(bob, lambda s: udp_audio(s) - before >= minimum,
                                           f"UDP voice below {minimum} packets after baseline {baseline}", timeout=30)
                    assert stats["udp_active"], "UDP was abandoned under moderate loss"
                    print(f"Lossy network ok: {udp_audio(stats) - before} datagrams, {stats['lost']} lost, {stats['late']} late, "
                          f"udp ping {stats['udp']['average_ms']:.0f} ms", flush=True)
                finally:
                    subprocess.run(["tc", "qdisc", "del", "dev", device, "root"], check=False)
            if args.block_udp:
                # Drop inbound UDP from the server on this host: replies stop, so the
                # UDP clients (Alice and Bob) must return to the tunnel and tell the
                # server to stop sending them UDP.
                iptables("-I", "INPUT", "-p", "udp", "--sport", str(args.port), "-j", "DROP")
                try:
                    for client in (alice, bob):
                        wait_transport(client, lambda s: not s["udp_active"], "UDP never deactivated", timeout=25)
                    # The client tunnels a ping as soon as it notices, so the server
                    # must already be using the TCP tunnel for both.
                    time.sleep(1.0)
                    talk(alice, bob, packets, 600)
                    talk(bob, alice, packets, 100)
                    print("Fallback to TCP while inbound UDP is blocked ok")
                finally:
                    iptables("-D", "INPUT", "-p", "udp", "--sport", str(args.port), "-j", "DROP")
                for client in (alice, bob):
                    wait_transport(client, lambda s: s["udp_active"], "UDP did not recover", timeout=40)
                # Both clients send voice on the recovered path before we
                # check which transport the server uses for Bob's downlink.
                talk(bob, alice, packets, 200)
                before = udp_audio(bob.transport)
                talk(alice, bob, packets, 700)
                wait_transport(bob, lambda s: udp_audio(s) > before + 3, "voice did not resume over UDP")
                print("UDP recovery ok")
        finally:
            for client in clients:
                client.close()


if __name__ == "__main__":
    main()
