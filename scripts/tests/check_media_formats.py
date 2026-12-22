"""Run the production MediaStore predicate with SQLite, including mislabeled audio."""
import sqlite3
import sys
from pathlib import Path
import xml.etree.ElementTree as ET

predicate, *args = Path(sys.argv[1]).read_text().splitlines()
db = sqlite3.connect(":memory:")
db.execute("CREATE TABLE audio (id INTEGER, is_music INTEGER, _display_name TEXT, mime_type TEXT)")
rows = [
    (1, 0, "Dzek.M4A", "application/octet-stream"),
    (2, 0, "Lossless.m4a", "audio/mp4"),
    (3, 0, "No suffix", "audio/x-m4a"),
    (4, 0, "AAC.AAC", None),
    (5, 0, "Wolf.FLAC", "audio/x-flac"),
    (6, 0, "No suffix", "audio/ALAC"),
    (7, 1, "Scanned song", None),
    (8, 0, "ringtone.bin", "application/octet-stream"),
    (9, 0, "video.mp4.tmp", "video/mp4"),
    (10, 0, None, None),
    (11, 0, "recording.caf", "audio/x-caf"),
]
db.executemany("INSERT INTO audio VALUES (?, ?, ?, ?)", rows)
assert [row[0] for row in db.execute("SELECT id FROM audio WHERE " + predicate + " ORDER BY id", args)] == [1,2,3,4,5,6,7,11]
ns = "{http://schemas.android.com/apk/res/android}"
path = Path(__file__).resolve().parents[2] / "android/AndroidManifest.xml"
manifest = ET.parse(path)
view_types = set()
for intent in manifest.findall(".//activity/intent-filter"):
    if any(a.get(ns+"name") == "android.intent.action.VIEW" for a in intent.findall("action")):
        view_types.update(d.get(ns+"mimeType") for d in intent.findall("data"))
assert {"audio/mp4", "audio/x-m4a", "audio/m4a", "audio/aac", "audio/alac", "audio/flac", "audio/mpeg"} <= view_types
print("PASS: M4A/ALAC/AAC and FLAC MediaStore rows, unknown MIME, non-audio exclusion, Android VIEW MIME")
