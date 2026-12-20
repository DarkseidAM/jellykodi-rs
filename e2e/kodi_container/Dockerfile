# syntax=docker/dockerfile:1
# Real-Kodi e2e tier (Task 14): Debian + Kodi 21 (Xvfb + Mesa software GL) with
# the repo's shipped addon installed and the built jellykodi-rs sidecar at the
# path service.py spawns (addon/bin/jellykodi-rs).
#
# run.sh stages a SLIM build context (the addon dirs plus the built binary —
#   docker build -f e2e/kodi_container/Dockerfile -t <image> <ctx>
# where <ctx> holds plugin.video.jellykodi/, repository.jellykodi/ and
# target/debug/jellykodi-rs) so a multi-GB cargo target/ never enters the
# context. COPY paths below are context-relative and match that layout.

FROM debian:trixie-slim

# kodi (21.2 on trixie — its live video DB is MyVideos131; the sidecar derives
# the staging name from whatever MyVideosNNN it finds), Xvfb for a
# headless display, Mesa software GL (llvmpipe) for Kodi's GL rendering, xauth
# which xvfb-run requires, python3 + python3-aiohttp (the Addons DB seeding
# below and the fake Jellyfin container the tier runs from this same image),
# and ca-certificates — without them the sidecar's reqwest client fails to
# build (even against http://) and Kodi's curl errors.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        kodi \
        xvfb \
        xauth \
        python3 \
        python3-aiohttp \
        ca-certificates \
        libgl1-mesa-dri \
        libglx-mesa0 \
    && rm -rf /var/lib/apt/lists/*

# Dummy audio output: route every ALSA PCM to the null plugin so Kodi opens an
# audio device headlessly (and the player starts without an audible sink).
RUN printf '%s\n' \
        'pcm.!default { type null }' \
        'ctl.!default { type null }' \
        > /etc/asound.conf

# The shipped addon exactly as the repo ships it, plus the repository addon its
# addon.xml <requires> (without it Kodi marks the plugin broken/disabled).
COPY plugin.video.jellykodi/ /root/.kodi/addons/plugin.video.jellykodi/
COPY repository.jellykodi/ /root/.kodi/addons/repository.jellykodi/
# The built sidecar, at the path service.py's binary_path() spawns.
COPY target/debug/jellykodi-rs /root/.kodi/addons/plugin.video.jellykodi/bin/jellykodi-rs
RUN chmod 0755 /root/.kodi/addons/plugin.video.jellykodi/bin/jellykodi-rs \
    && mkdir -p /root/.kodi/userdata /root/.kodi/temp

# Pre-seed the Addons DB with the two shipped addons marked INSTALLED+ENABLED.
# Kodi's first scan registers manually-placed ~/.kodi/addons as enabled=0 (its
# "unknown source" default), which would leave plugin.video.jellykodi's
# xbmc.service unstarted and the sidecar dead — this is the same install-state
# record a repo-zip install writes. Schema mirrors Kodi 21.2's Addons33.db.
RUN <<'EOS'
python3 - <<'PY'
import os
import sqlite3

os.makedirs("/root/.kodi/userdata/Database", exist_ok=True)
conn = sqlite3.connect("/root/.kodi/userdata/Database/Addons33.db")
conn.executescript(
    """
    CREATE TABLE addonlinkrepo (idRepo integer, idAddon integer);
    CREATE TABLE addons (id INTEGER PRIMARY KEY,metadata BLOB,addonID TEXT NOT NULL,
        version TEXT NOT NULL,name TEXT NOT NULL,summary TEXT NOT NULL,news TEXT NOT NULL,
        description TEXT NOT NULL);
    CREATE TABLE installed (id INTEGER PRIMARY KEY, addonID TEXT UNIQUE, enabled BOOLEAN,
        installDate TEXT, lastUpdated TEXT, lastUsed TEXT, origin TEXT NOT NULL DEFAULT '',
        disabledReason INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE package (id integer primary key, addonID text, filename text, hash text);
    CREATE TABLE repo (id integer primary key, addonID text,checksum text, lastcheck text,
        version text, nextcheck TEXT);
    CREATE TABLE update_rules (id integer primary key, addonID TEXT, updateRule INTEGER);
    CREATE TABLE version (idVersion integer, iCompressCount integer);
    CREATE INDEX idxAddons ON addons(addonID);
    CREATE UNIQUE INDEX idxPackage ON package(filename);
    CREATE UNIQUE INDEX idxUpdate_rules ON update_rules(addonID, updateRule);
    CREATE UNIQUE INDEX ix_addonlinkrepo_1 ON addonlinkrepo ( idAddon, idRepo );
    CREATE UNIQUE INDEX ix_addonlinkrepo_2 ON addonlinkrepo ( idRepo, idAddon );
    """
)
conn.execute("INSERT INTO version (idVersion, iCompressCount) VALUES (33, 0)")
conn.executemany(
    "INSERT INTO installed (addonID, enabled, installDate, origin, disabledReason) "
    "VALUES (?, 1, '2026-01-01 00:00:00', '', 0)",
    [("plugin.video.jellykodi",), ("repository.jellykodi",)],
)
conn.commit()
PY
EOS

# Pre-seeded userdata (deterministic, baked into the image):
#  - advancedsettings.xml: the JSON-RPC block current Kodi actually reads here
#    (compactoutput/tcpport — verified against Kodi 21.2 AdvancedSettings.cpp;
#    HTTP JSON-RPC itself is enabled via guisettings.xml below).
#  - guisettings.xml: webserver + HTTP JSON-RPC without auth, the dummy ALSA
#    default audio device, and zeroconf/UPnP off (a headless container has no
#    D-Bus/avahi — Kodi 21.2 aborts on a libsystemd fd-util assert inside
#    CZeroconfAvahi's failure path without them). run.sh bind-mounts a
#    port-parameterized copy of this file when JELLYKODI_E2E_KODI_PORT != 8080.
#    Auth is NOT the isolation boundary: the container runs on a dedicated
#    bridge network with only the webserver port published on host loopback,
#    so this listener is unreachable from other machines.
#    The sidecar's config.json (server_url of the fake) is bind-mounted by
#    run.sh at runtime — the fake's port is only known then.
COPY <<'EOF' /root/.kodi/userdata/advancedsettings.xml
<?xml version="1.0" encoding="UTF-8"?>
<advancedsettings>
  <jsonrpc>
    <compactoutput>false</compactoutput>
    <tcpport>9090</tcpport>
  </jsonrpc>
</advancedsettings>
EOF

COPY <<'EOF' /root/.kodi/userdata/guisettings.xml
<?xml version="1.0" encoding="UTF-8"?>
<settings version="2">
    <setting id="audiooutput.audiodevice">ALSA:default</setting>
    <setting id="audiooutput.passthrough">false</setting>
    <setting id="services.upnp">false</setting>
    <setting id="services.webserver">true</setting>
    <setting id="services.webserverauthentication">false</setting>
    <setting id="services.webserverport">8080</setting>
    <setting id="services.webserverssl">false</setting>
    <setting id="services.zeroconf">false</setting>
    <viewstates/>
    <resolutions>
        <resolution>
            <description>1280x720</description>
            <pixelratio>1.000000</pixelratio>
            <refreshrate>60.000</refreshrate>
        </resolution>
    </resolutions>
</settings>
EOF

# Addon settings: disable the "Choose Version" and "Resume" modals — any
# Dialog() blocks a headless Player.Open forever. Value given as both element
# text and value= attribute — Kodi's settings loader has used both encodings.
COPY <<'EOF' /root/.kodi/userdata/addon_data/plugin.video.jellykodi/settings.xml
<?xml version="1.0" encoding="UTF-8"?>
<settings version="1">
    <setting id="version_prompt" value="false">false</setting>
    <setting id="resume_prompt" value="false">false</setting>
</settings>
EOF

# Software GL everywhere; HOME stays /root (Kodi's special://home).
ENV HOME=/root \
    LIBGL_ALWAYS_SOFTWARE=1 \
    GALLIUM_DRIVER=llvmpipe

# run.sh drives the container lifecycle (xvfb-run kodi is the container cmd).
