#!/usr/bin/env python3
"""A fake desktop secret service on the session bus. Used only by tests (keychain_hang.rs and
scripts/e2e-keychain-wait.sh), on a private bus they start themselves. Needs python3-dbus,
python3-gi and the openssl command line tool (the last only for the "unlock-delay" mode).

    fake_secret_service.py [silent]
        Owns org.freedesktop.secrets and never answers a method call, like a wedged
        gnome-keyring (it does not even answer org.freedesktop.DBus.Peer.Ping).

    fake_secret_service.py dismiss
        As unlock-delay, but Unlock hands back a prompt that the user dismisses at once (the
        desktop's own unlock dialog closed with Cancel): the collection stays locked and every
        read or write fails with "prompt dismissed".

    fake_secret_service.py unlock-delay SECONDS
        A small working service: it answers Ping and property reads at once, its default
        collection starts locked, and Unlock blocks for SECONDS (as a real keyring does while the
        user types the login password into its own dialog) and then succeeds. Items are kept in
        memory; the Diffie-Hellman session encryption of the protocol is implemented for real.
"""
import hashlib
import hmac
import os
import signal
import subprocess
import sys
import time

import dbus
import dbus.lowlevel
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
mode = sys.argv[1] if len(sys.argv) > 1 else "silent"

if mode == "silent":

    def swallow(_conn, msg):
        # Handled, never replied to: the caller waits for ever.
        if msg.get_type() == 1:  # method call
            return dbus.lowlevel.HANDLER_RESULT_HANDLED
        return dbus.lowlevel.HANDLER_RESULT_NOT_YET_HANDLED

    bus.add_message_filter(swallow)
    name = dbus.service.BusName("org.freedesktop.secrets", bus)
    print("ready", flush=True)
    try:
        GLib.MainLoop().run()
    except KeyboardInterrupt:
        sys.exit(0)
    sys.exit(0)

# ---- unlock-delay: a minimal but real secret service -----------------------------------------

DELAY = float(sys.argv[2]) if len(sys.argv) > 2 else 5.0
P = int(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74"
    "020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F1437"
    "4FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED"
    "EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE65381FFFFFFFFFFFFFFFF",
    16,
)
SVC = "/org/freedesktop/secrets"
COLL = "/org/freedesktop/secrets/collection/login"
state = {"locked": True, "unlock_calls": 0, "sessions": {}, "items": {}, "next": 1}


def aes(key, iv, data, decrypt):
    cmd = ["openssl", "enc", "-aes-128-cbc", "-K", key.hex(), "-iv", iv.hex()]
    if decrypt:
        cmd.append("-d")
    return subprocess.run(cmd, input=data, capture_output=True, check=True).stdout


def hkdf16(ikm):
    prk = hmac.new(b"\0" * 32, ikm, hashlib.sha256).digest()
    return hmac.new(prk, b"\x01", hashlib.sha256).digest()[:16]


class Props(dbus.service.Object):
    """org.freedesktop.DBus.Properties over `self.props(interface)`."""

    def props(self, interface):
        return {}

    @dbus.service.method(dbus.PROPERTIES_IFACE, in_signature="ss", out_signature="v")
    def Get(self, interface, name):
        p = self.props(interface)
        if name not in p:
            raise dbus.exceptions.DBusException("no such property", name=
                "org.freedesktop.DBus.Error.UnknownProperty")
        return p[name]

    @dbus.service.method(dbus.PROPERTIES_IFACE, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        return self.props(interface)

    @dbus.service.method(dbus.PROPERTIES_IFACE, in_signature="ssv", out_signature="")
    def Set(self, interface, name, value):
        self.set_prop(interface, name, value)

    def set_prop(self, interface, name, value):
        pass


class Item(Props):
    IFACE = "org.freedesktop.Secret.Item"

    def __init__(self, path, attrs, label, secret):
        super().__init__(bus, path)
        self.path, self.attrs, self.label, self.secret = path, attrs, label, secret

    def props(self, interface):
        return {
            "Locked": dbus.Boolean(state["locked"], variant_level=1),
            "Attributes": dbus.Dictionary(self.attrs, signature="ss", variant_level=1),
            "Label": dbus.String(self.label, variant_level=1),
            "Created": dbus.UInt64(0, variant_level=1),
            "Modified": dbus.UInt64(0, variant_level=1),
        }

    def set_prop(self, interface, name, value):
        if name == "Label":
            self.label = str(value)
        elif name == "Attributes":
            self.attrs = {str(k): str(v) for k, v in value.items()}

    def pack(self, session):
        key = state["sessions"][str(session)]
        iv = os.urandom(16)
        ct = aes(key, iv, self.secret, False)
        return dbus.Struct(
            (dbus.ObjectPath(session), dbus.ByteArray(iv), dbus.ByteArray(ct), "application/octet-stream"),
            signature="oayays",
        )

    @dbus.service.method(IFACE, in_signature="o", out_signature="(oayays)")
    def GetSecret(self, session):
        return self.pack(session)

    @dbus.service.method(IFACE, in_signature="(oayays)", out_signature="")
    def SetSecret(self, secret):
        self.secret = unpack(secret)

    @dbus.service.method(IFACE, in_signature="", out_signature="o")
    def Delete(self):
        state["items"].pop(self.path, None)
        self.remove_from_connection()
        return dbus.ObjectPath("/")


def unpack(secret):
    session, iv, value, _ct = secret
    key = state["sessions"][str(session)]
    return aes(key, bytes(iv), bytes(value), True)


class Collection(Props):
    IFACE = "org.freedesktop.Secret.Collection"

    def props(self, interface):
        return {
            "Locked": dbus.Boolean(state["locked"], variant_level=1),
            "Label": dbus.String("login", variant_level=1),
            "Items": dbus.Array([dbus.ObjectPath(p) for p in state["items"]], signature="o", variant_level=1),
            "Created": dbus.UInt64(0, variant_level=1),
            "Modified": dbus.UInt64(0, variant_level=1),
        }

    @dbus.service.method(IFACE, in_signature="a{sv}(oayays)b", out_signature="oo")
    def CreateItem(self, properties, secret, replace):
        attrs = {str(k): str(v) for k, v in properties.get("org.freedesktop.Secret.Item.Attributes", {}).items()}
        label = str(properties.get("org.freedesktop.Secret.Item.Label", ""))
        value = unpack(secret)
        if replace:
            for path, it in state["items"].items():
                if it.attrs == attrs:
                    it.secret, it.label = value, label
                    return dbus.ObjectPath(path), dbus.ObjectPath("/")
        path = "%s/%d" % (COLL, state["next"])
        state["next"] += 1
        state["items"][path] = Item(path, attrs, label, value)
        return dbus.ObjectPath(path), dbus.ObjectPath("/")

    @dbus.service.method(IFACE, in_signature="a{ss}", out_signature="ao")
    def SearchItems(self, attributes):
        return search(attributes)

    @dbus.service.method(IFACE, in_signature="", out_signature="o")
    def Delete(self):
        return dbus.ObjectPath("/")


def search(attributes):
    want = {str(k): str(v) for k, v in attributes.items()}
    return dbus.Array(
        [dbus.ObjectPath(p) for p, it in state["items"].items() if all(it.attrs.get(k) == v for k, v in want.items())],
        signature="o",
    )


class Service(Props):
    IFACE = "org.freedesktop.Secret.Service"

    def props(self, interface):
        return {"Collections": dbus.Array([dbus.ObjectPath(COLL)], signature="o", variant_level=1)}

    @dbus.service.method(IFACE, in_signature="sv", out_signature="vo")
    def OpenSession(self, algorithm, inp):
        priv = int.from_bytes(os.urandom(128), "big")
        pub = pow(2, priv, P)
        shared = pow(int.from_bytes(bytes(inp), "big"), priv, P)
        key = hkdf16(shared.to_bytes(128, "big"))
        path = "/org/freedesktop/secrets/session/s%d" % (len(state["sessions"]) + 1)
        state["sessions"][path] = key
        out = dbus.Array([dbus.Byte(b) for b in pub.to_bytes(128, "big")], signature="y", variant_level=1)
        return out, dbus.ObjectPath(path)

    @dbus.service.method(IFACE, in_signature="s", out_signature="o")
    def ReadAlias(self, name):
        return dbus.ObjectPath(COLL if name == "default" else "/")

    @dbus.service.method(IFACE, in_signature="a{ss}", out_signature="aoao")
    def SearchItems(self, attributes):
        found = search(attributes)
        if state["locked"]:
            return dbus.Array([], signature="o"), found
        return found, dbus.Array([], signature="o")

    @dbus.service.method(IFACE, in_signature="ao", out_signature="aoo", async_callbacks=("ok", "err"))
    def Unlock(self, objects, ok, err):
        state["unlock_calls"] += 1
        if mode == "dismiss" and state["locked"]:
            ok(dbus.Array([], signature="o"), dbus.ObjectPath(PROMPT))
            return
        objs = dbus.Array([dbus.ObjectPath(str(o)) for o in objects], signature="o")
        if not state["locked"]:
            ok(objs, dbus.ObjectPath("/"))
            return

        def done():
            state["locked"] = False
            ok(objs, dbus.ObjectPath("/"))
            return False

        # The real keyring answers when the user is done with its dialog.
        GLib.timeout_add(int(DELAY * 1000), done)

    @dbus.service.method(IFACE, in_signature="ao", out_signature="aoo")
    def Lock(self, objects):
        state["locked"] = True
        return dbus.Array([], signature="o"), dbus.ObjectPath("/")


PROMPT = "/org/freedesktop/secrets/prompt/p1"


class Prompt(dbus.service.Object):
    """The unlock dialog, dismissed by the user as soon as it is shown."""

    IFACE = "org.freedesktop.Secret.Prompt"

    @dbus.service.method(IFACE, in_signature="s", out_signature="")
    def Prompt(self, window_id):
        GLib.timeout_add(200, self.finish)

    def finish(self):
        self.Completed(True, dbus.String(""))
        return False

    @dbus.service.method(IFACE, in_signature="", out_signature="")
    def Dismiss(self):
        pass

    @dbus.service.signal(IFACE, signature="bv")
    def Completed(self, dismissed, result):
        pass


prompt = Prompt(bus, PROMPT)
service = Service(bus, SVC)
collection = Collection(bus, COLL)
# Started by D-Bus activation the service may be slow to take its name (a keyring that needs a
# while to start): FAKE_START_DELAY seconds, set by the activation wrapper in the test's temp dir.
time.sleep(float(os.environ.get("FAKE_START_DELAY", "0")))
name = dbus.service.BusName("org.freedesktop.secrets", bus)


def relock():
    # SIGUSR1: the keyring locks itself again (the next write needs another unlock).
    state["locked"] = True
    return True


def unlock_now():
    # SIGUSR2: the collection is unlocked without any prompt (a test uses it to store an entry in
    # `dismiss` mode, then locks it again with SIGUSR1).
    state["locked"] = False
    return True


GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGUSR1, relock)
GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGUSR2, unlock_now)
print("ready", flush=True)
try:
    GLib.MainLoop().run()
except KeyboardInterrupt:
    sys.exit(0)
