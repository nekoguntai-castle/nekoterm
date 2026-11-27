#!/usr/bin/env python3
"""A fake desktop secret service that owns org.freedesktop.secrets on the session bus and never
answers a method call, like a wedged gnome-keyring. Used only by tests/keychain_hang.rs, on a
private bus it starts itself. Needs python3-dbus and python3-gi."""
import sys

import dbus
import dbus.lowlevel
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()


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
