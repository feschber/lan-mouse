from gi.repository import Gio, GLib

bus = Gio.bus_get_sync(Gio.BusType.SESSION)
name = "org.freedesktop.systemd1"
path = "/org/freedesktop/systemd1/unit/lan_2dmouse_2eservice"
props = "org.freedesktop.DBus.Properties"

def refresh(*args):
    try:
        result = bus.call_sync(name, path, props, "Get",
            GLib.Variant("(ss)", (name + ".Unit", "ActiveState")),
            None, Gio.DBusCallFlags.NONE, 3000, None)
        print(result.unpack()[0], flush=True)
    except GLib.Error:
        # Stopped units may be unloaded.
        print("inactive", flush=True)
    return False

bus.signal_subscribe(name, props, "PropertiesChanged", path, name + ".Unit",
                     Gio.DBusSignalFlags.NONE, refresh)
bus.call_sync(name, "/org/freedesktop/systemd1", name + ".Manager", "Subscribe",
              None, None, Gio.DBusCallFlags.NONE, 3000, None)
refresh()
GLib.MainLoop().run()
