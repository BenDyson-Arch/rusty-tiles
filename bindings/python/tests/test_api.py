"""Exercise the installed native extension using only the Python standard library."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import contextlib
import io
import importlib.metadata
import hashlib
import json
import math
import os
from pathlib import Path
import inspect
import platform
import re
import shutil
import subprocess
import sqlite3
import struct
import subprocess
import sys
import tempfile
import unittest
import zipfile
import zlib

import rusty_tiles

ROOT = Path(sys.argv.pop(1))
EXAMPLE = ROOT / "tests/fixtures/example.gltf"
BUDGET_MATRIX = json.loads((ROOT / "tests/fixtures/memory_budget_matrix.json").read_text(encoding="utf-8"))
# Optional: the CLI binary for the parity checks (the wheel runner keeps PATH empty).
CLI = os.environ.get("RUSTY_TILES_BIN") or None


def write_las(path, *, epsg=None):
    """Invented LAS 1.2, format 0, with four local XYZ points."""
    points = [(0, 0, 0), (100, 0, 0), (0, 100, 0), (100, 100, 100)]
    header = bytearray(227)
    header[:4] = b"LASF"
    header[24:26] = bytes((1, 2))
    vlr = b""
    if epsg is not None:
        keys = struct.pack("<12H", 1, 1, 0, 2, 1024, 0, 1, 2, 2048, 0, 1, epsg)
        vlr = struct.pack("<H16sHH32s", 0, b"LASF_Projection", 34735, len(keys), b"CRS") + keys
    struct.pack_into("<HII", header, 94, 227, 227 + len(vlr), bool(vlr))
    struct.pack_into("<BHI", header, 104, 0, 20, len(points))
    struct.pack_into("<I", header, 111, len(points))
    struct.pack_into("<3d", header, 131, 0.01, 0.01, 0.01)
    struct.pack_into("<6d", header, 179, 1, 0, 1, 0, 1, 0)
    with path.open("wb") as stream:
        stream.write(header)
        stream.write(vlr)
        for x, y, z in points:
            stream.write(struct.pack("<iiiHBBbBH", x, y, z, 7, 9, 2, 0, 0, 0))


def write_local_mesh(path, *, extras=False):
    """Hand-authored embedded GLB with three unindexed, untextured triangles."""
    points = [(x + dx, y, z) for dx in (0, 3, 6)
              for x, y, z in ((0, 0, 0), (1, 0, 0), (0, 1, 0))]
    payload = b"".join(struct.pack("<3f", *point) for point in points)
    document = {
        "asset": {"version": "2.0"}, "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0, "translation": [10, 2, 3]}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
        "buffers": [{"byteLength": len(payload)}],
        "bufferViews": [{"buffer": 0, "byteLength": len(payload)}],
        "accessors": [{"bufferView": 0, "componentType": 5126, "count": 9,
                       "type": "VEC3", "min": [0, 0, 0], "max": [7, 1, 0]}],
    }
    if extras:
        document["extras"] = {"not_supported": True}
    encoded = json.dumps(document, separators=(",", ":")).encode()
    encoded += b" " * (-len(encoded) % 4)
    path.write_bytes(struct.pack("<III", 0x46546C67, 2, 28 + len(encoded) + len(payload))
                     + struct.pack("<II", len(encoded), 0x4E4F534A) + encoded
                     + struct.pack("<II", len(payload), 0x004E4942) + payload)


def write_grid_mesh(path, n=100):
    """Indexed, gently curved n x n grid (2 n^2 untextured triangles), enough for coarse HLOD tiles."""
    points = [struct.unpack("<3f", struct.pack("<3f", i * 0.5,
                                               math.sin(i * 0.5 * 0.31) + math.cos(j * 0.5 * 0.17),
                                               j * 0.5))
              for j in range(n + 1) for i in range(n + 1)]
    positions = b"".join(struct.pack("<3f", *point) for point in points)
    indices = bytearray()
    for j in range(n):
        for i in range(n):
            a = j * (n + 1) + i
            indices += struct.pack("<6I", a, a + n + 1, a + 1, a + 1, a + n + 1, a + n + 2)
    payload = positions + bytes(indices)
    low = [min(point[axis] for point in points) for axis in range(3)]
    high = [max(point[axis] for point in points) for axis in range(3)]
    document = {
        "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "indices": 1}]}],
        "buffers": [{"byteLength": len(payload)}],
        "bufferViews": [{"buffer": 0, "byteOffset": 0, "byteLength": len(positions)},
                        {"buffer": 0, "byteOffset": len(positions), "byteLength": len(indices)}],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": (n + 1) ** 2, "type": "VEC3",
             "min": low, "max": high},
            {"bufferView": 1, "componentType": 5125, "count": 6 * n * n, "type": "SCALAR"}],
    }
    encoded = json.dumps(document, separators=(",", ":")).encode()
    encoded += b" " * (-len(encoded) % 4)
    path.write_bytes(struct.pack("<III", 0x46546C67, 2, 28 + len(encoded) + len(payload))
                     + struct.pack("<II", len(encoded), 0x4E4F534A) + encoded
                     + struct.pack("<II", len(payload), 0x004E4942) + payload)


def png_rgba(width, height, pixel):
    """Minimal RGBA8 PNG (filter 0 rows) written with zlib."""
    rows = b"".join(b"\0" + b"".join(bytes(pixel(x, y)) for x in range(width)) for y in range(height))

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    header = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b"")


def write_textured_grid(path, n=100):
    """Indexed n x n grid with TEXCOORD_0 and one embedded PNG base colour page."""
    points = [struct.unpack("<3f", struct.pack("<3f", i * 0.5, math.sin(i * 0.15) + math.cos(j * 0.08), j * 0.5))
              for j in range(n + 1) for i in range(n + 1)]
    positions = b"".join(struct.pack("<3f", *point) for point in points)
    uvs = b"".join(struct.pack("<2f", i / n, j / n) for j in range(n + 1) for i in range(n + 1))
    indices = bytearray()
    for j in range(n):
        for i in range(n):
            a = j * (n + 1) + i
            indices += struct.pack("<6I", a, a + n + 1, a + 1, a + 1, a + n + 1, a + n + 2)
    image = png_rgba(64, 64, lambda x, y: (x * 4, y * 4, (x + y) * 2, 255))
    views = [positions, uvs, bytes(indices), image]
    offsets = [sum(len(v) for v in views[:k]) for k in range(len(views))]
    payload = b"".join(views)
    document = {
        "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}], "nodes": [{"mesh": 0}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0, "TEXCOORD_0": 1}, "indices": 2,
                                    "material": 0}]}],
        "materials": [{"pbrMetallicRoughness": {"baseColorTexture": {"index": 0}}}],
        "textures": [{"source": 0, "sampler": 0}],
        "samplers": [{"magFilter": 9729, "minFilter": 9987}],
        "images": [{"bufferView": 3, "mimeType": "image/png"}],
        "buffers": [{"byteLength": len(payload)}],
        "bufferViews": [{"buffer": 0, "byteOffset": o, "byteLength": len(v)} for o, v in zip(offsets, views)],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": (n + 1) ** 2, "type": "VEC3",
             "min": [min(p[a] for p in points) for a in range(3)],
             "max": [max(p[a] for p in points) for a in range(3)]},
            {"bufferView": 1, "componentType": 5126, "count": (n + 1) ** 2, "type": "VEC2"},
            {"bufferView": 2, "componentType": 5125, "count": 6 * n * n, "type": "SCALAR"}],
    }
    encoded = json.dumps(document, separators=(",", ":")).encode()
    encoded += b" " * (-len(encoded) % 4)
    payload += b"\0" * (-len(payload) % 4)
    path.write_bytes(struct.pack("<III", 0x46546C67, 2, 28 + len(encoded) + len(payload))
                     + struct.pack("<II", len(encoded), 0x4E4F534A) + encoded
                     + struct.pack("<II", len(payload), 0x004E4942) + payload)


def glb_document(data):
    """The JSON chunk and BIN chunk of a GLB."""
    magic, version, length = struct.unpack_from("<III", data)
    assert (magic, version, length) == (0x46546C67, 2, len(data))
    json_length = struct.unpack_from("<I", data, 12)[0]
    document = json.loads(data[20:20 + json_length])
    return document, data[28 + json_length:]


def view_of(document, binary, index):
    view = document["bufferViews"][index]
    start = view.get("byteOffset", 0)
    return binary[start:start + view["byteLength"]]


class WheelAPI(unittest.TestCase):
    def textured_tiles(self):
        """A textured grid tiled into an archive, with its listed tiles and leaves."""
        source = self.root / "textured.glb"
        write_textured_grid(source)
        output = rusty_tiles.mesh_to_tileset(source, self.root / "textured.3tz", jobs=1).output
        tiles = rusty_tiles.list_tiles(output)
        return source, output, tiles, [tile for tile in tiles if tile["role"] == "leaf"]

    def test_decoded_tile_views_list_members_and_export_plain_glb_and_arrays(self):
        source, output, tiles, leaves = self.textured_tiles()
        self.assertEqual(set(tiles[0]), {"uri", "depth", "role", "geometric_error", "transform"})
        self.assertEqual((tiles[0]["depth"], tiles[0]["role"]), (0, "coarse"))
        self.assertGreaterEqual(len(leaves), 2)
        self.assertTrue(all(tile["depth"] > 0 for tile in leaves))
        with zipfile.ZipFile(output) as archive:
            self.assertEqual(sorted(t["uri"] for t in tiles),
                             sorted(n for n in archive.namelist() if n.endswith(".glb")))
            published = {t["uri"]: archive.read(t["uri"]) for t in tiles}
            unpacked = self.root / "unpacked"
            archive.extractall(unpacked)
        self.assertEqual(rusty_tiles.list_tiles(unpacked), tiles)
        for tile, label_set in ((tiles[0], {"source_primitive"}),
                                (leaves[0], {"source_primitive", "source_triangle"})):
            source_document, _ = glb_document(published[tile["uri"]])
            self.assertIn("EXT_meshopt_compression", source_document["extensionsRequired"])
            self.assertIn("KHR_texture_basisu", source_document["extensionsRequired"])
            plain = rusty_tiles.decode_tile(output, tile["uri"], format="glb")
            self.assertIsInstance(plain, bytes)
            self.assertEqual(rusty_tiles.decode_tile(unpacked, tile["uri"]), plain)
            document, binary = glb_document(plain)
            text = json.dumps(document)
            for codec in ("EXT_meshopt_compression", "KHR_texture_basisu", "image/ktx2"):
                self.assertNotIn(codec, text)
            self.assertEqual(len(document["buffers"]), 1)
            self.assertIn("EXT_structural_metadata", document["extensionsUsed"])
            self.assertEqual(document["samplers"], source_document["samplers"])
            self.assertEqual(document["materials"], source_document["materials"])
            for image in document["images"]:
                self.assertEqual(image["mimeType"], "image/png")
                self.assertEqual(view_of(document, binary, image["bufferView"])[:8], b"\x89PNG\r\n\x1a\n")
            primitive = document["meshes"][0]["primitives"][0]
            labels = {f["label"] for f in primitive["extensions"]["EXT_mesh_features"]["featureIds"]}
            self.assertEqual(labels, label_set)
        with self.assertRaises(rusty_tiles.InvalidRequestError) as caught:
            rusty_tiles.decode_tile(output, "tileset.json")
        self.assertEqual(caught.exception.kind, "invalid_request")
        with self.assertRaises(rusty_tiles.InvalidRequestError):
            rusty_tiles.decode_tile(output, tiles[0]["uri"], format="gltf")
        with self.assertRaises(TypeError):
            rusty_tiles.decode_tile(output, tiles[0]["uri"], "glb")
        with self.assertRaises(rusty_tiles.TilesIOError):
            rusty_tiles.list_tiles(self.root / "missing.3tz")
        with self.assertRaises(rusty_tiles.DataError):
            rusty_tiles.list_tiles(source)
        try:
            import numpy
        except ImportError:
            with self.assertRaises(rusty_tiles.EnvironmentError):
                rusty_tiles.decode_tile(output, leaves[0]["uri"], format="arrays")
            return
        for tile in (tiles[0], leaves[0]):
            decoded = rusty_tiles.decode_tile(output, tile["uri"], format="arrays")
            self.assertEqual((decoded["uri"], decoded["role"]), (tile["uri"], tile["role"]))
            self.assertEqual(decoded["transform"].tolist(), tile["transform"])
            self.assertEqual(decoded["root_transform"].shape, (4, 4))
            self.assertTrue(decoded["pages"])
            for page in decoded["pages"]:
                self.assertEqual((page.ndim, page.shape[2], page.dtype), (3, 4, numpy.uint8))
            for p in decoded["primitives"]:
                n = len(p["positions"])
                self.assertEqual((p["positions"].dtype, p["positions"].shape), (numpy.float64, (n, 3)))
                self.assertEqual(p["indices"].dtype, numpy.uint32)
                self.assertEqual(p["indices"].shape[1], 3)
                self.assertLess(int(p["indices"].max()), n)
                self.assertTrue(numpy.isfinite(p["positions"]).all())
                if p["material"] is not None:
                    self.assertEqual(p["uvs"][0].shape, (n, 2))
                    texture = decoded["materials"][p["material"]]["pbrMetallicRoughness"]["baseColorTexture"]
                    self.assertLess(decoded["textures"][texture["index"]]["source"], len(decoded["pages"]))
                for ids in p["feature_ids"]:
                    corners = ids["values"][p["indices"]]
                    self.assertTrue((corners == corners[:, :1]).all(), "per-face feature IDs")
                    table = decoded["property_tables"][ids["property_table"]]
                    self.assertEqual((table["class"], table["count"]), (ids["label"], ids["feature_count"]))
                    self.assertLess(int(ids["values"].max()), table["count"])
            # Positions are in the Z-up tile frame: the grid's height (source glTF y) is z.
            heights = numpy.concatenate([p["positions"][:, 2] for p in decoded["primitives"]])
            self.assertLessEqual(float(abs(heights).max()), 2.01)

    def test_decoded_tile_views_refuse_hostile_content_with_typed_limits(self):
        def glb(document, payload=b""):
            encoded = json.dumps(document, separators=(",", ":")).encode()
            encoded += b" " * (-len(encoded) % 4)
            payload += b"\0" * (-len(payload) % 4)
            chunk = struct.pack("<II", len(payload), 0x004E4942) + payload if payload else b""
            return (struct.pack("<III", 0x46546C67, 2, 20 + len(encoded) + len(chunk))
                    + struct.pack("<II", len(encoded), 0x4E4F534A) + encoded + chunk)

        tileset = self.root / "hostile"
        tileset.mkdir()
        box = [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]
        tiles = [{"boundingVolume": {"box": box}, "geometricError": 0, "content": {"uri": uri}}
                 for uri in ("huge.glb", "link.glb")]
        (tileset / "tileset.json").write_text(json.dumps({
            "asset": {"version": "1.1"}, "geometricError": 1,
            "root": {"boundingVolume": {"box": box}, "geometricError": 1, "children": tiles}}))
        # A viewless POSITION accessor claiming 2**40 vertices: 1 KB that must not allocate.
        (tileset / "huge.glb").write_bytes(glb({
            "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}], "nodes": [{"mesh": 0}],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
            "accessors": [{"componentType": 5126, "count": 2 ** 40, "type": "VEC3"}]}))
        self.assertEqual([t["uri"] for t in rusty_tiles.list_tiles(tileset)], ["huge.glb", "link.glb"])
        try:
            os.symlink(tileset / "huge.glb", tileset / "link.glb")
        except (OSError, NotImplementedError, AttributeError):
            pass  # Symlinks need privileges on Windows; the refusal is then not exercised.
        else:
            with self.assertRaises(rusty_tiles.UnsupportedError):
                rusty_tiles.decode_tile(tileset, "link.glb")
        self.assertIsInstance(rusty_tiles.decode_tile(tileset, "huge.glb"), bytes)
        try:
            import numpy  # noqa: F401
        except ImportError:
            return
        with self.assertRaises(rusty_tiles.ResourceLimitError) as caught:
            rusty_tiles.decode_tile(tileset, "huge.glb", format="arrays")
        limit = caught.exception.limit
        self.assertEqual((limit["limit"], limit["value"], limit["derivation"]),
                         ("decodedBytes", 2 ** 30, "fixed"))
        self.assertGreater(limit["observed"], limit["value"])
        self.assertEqual(caught.exception.kind, "resource_limit")

    @unittest.skipUnless("bpy" in sys.modules, "runs inside Blender only")
    def test_blender_imports_decoded_plain_glb(self):
        """Blender's bundled glTF importer reads each plain GLB with its page, UVs and IDs."""
        try:
            import numpy  # noqa: F401
        except ImportError:
            # Blender's own glTF importer imports numpy; a distribution Blender running on a
            # system Python without it cannot import any glTF.
            self.skipTest("this Blender's Python lacks numpy, which its glTF importer needs")
        _, output, tiles, leaves = self.textured_tiles()
        for tile, labels in ((tiles[0], {"source_primitive"}),
                             (leaves[0], {"source_primitive", "source_triangle"})):
            self.check_blender_import(rusty_tiles.decode_tile(output, tile["uri"], format="glb"), labels)

    def check_blender_import(self, plain, labels):
        import bpy
        path = self.root / "blender-view.glb"
        path.write_bytes(plain)
        bpy.ops.wm.read_factory_settings(use_empty=True)
        result = bpy.ops.import_scene.gltf(filepath=str(path))
        self.assertEqual(result, {"FINISHED"})
        meshes = [o for o in bpy.context.scene.objects if o.type == "MESH"]
        self.assertTrue(meshes)
        textured = [o for o in meshes if any(
            n.type == "TEX_IMAGE" and n.image is not None and n.image.size[0] > 0
            for slot in o.material_slots if slot.material and slot.material.use_nodes
            for n in slot.material.node_tree.nodes)]
        self.assertTrue(textured, "a base colour image node with pixels")
        self.assertTrue(all(o.data.uv_layers for o in textured))
        names = {a.name for o in meshes for a in o.data.attributes}
        expected = {f"_FEATURE_ID_{i}" for i in range(len(labels))}
        self.assertTrue(expected <= names, names)

    def test_tiler_installed_result_matches_archive_report_and_keeps_diagnostics(self):
        source = self.root / "tiler.glb"
        write_local_mesh(source)
        output = self.root / "tiler.3tz"
        events = []

        def observe(event):
            self.assertFalse(output.exists(), "required callback ran after installation")
            events.append(event)

        result = rusty_tiles.mesh_to_tileset(source, output, jobs=1, callback=observe)
        self.assertIsInstance(result, rusty_tiles.TilerResult)
        self.assertTrue(result.output.samefile(output))
        self.assertTrue(result.archive)
        self.assertEqual(result.cleanup_diagnostics, [])
        with zipfile.ZipFile(output) as archive:
            self.assertEqual(result.report, json.loads(archive.read("conversion.json")))
            self.assertIn("tileset.json", archive.namelist())
        report = result.report
        self.assertEqual(report["schema_version"], 1)
        self.assertEqual(report["operation"], "mesh_tiler")
        self.assertEqual((report["tiles_version"], report["gltf_version"]), ("1.1", "2.0"))
        self.assertEqual(report["triangles"], 3)
        self.assertEqual(report["profile"], "balanced")
        self.assertEqual(report["source_coordinates"], "local-gltf")
        self.assertEqual(report["coordinates"], "local-gltf")
        self.assertIsNone(report["root_transform"])
        self.assertNotIn("diagnostics", report)
        self.assertNotIn("requested_jobs", report)
        self.assertEqual(result.diagnostics["leaf_delivery"]["jobs"], 1)
        self.assertEqual(result.diagnostics["archive_bytes"], output.stat().st_size)
        self.assertTrue(any(event.get("phase") == "ready_to_publish" for event in events))
        with self.assertRaises(AttributeError):
            result.output = self.root / "redirected.3tz"

    def test_inspect_mesh_reports_topology_and_writes_geojson_like_the_cli(self):
        source = self.root / "inspect.glb"
        write_local_mesh(source)
        geojson = self.root / "inspect.geojson"
        events = []
        # An unplaced source has no WGS84 position: local metres must be asked for.
        with self.assertRaises(rusty_tiles.InvalidRequestError):
            rusty_tiles.inspect_mesh(source, geojson=geojson)
        self.assertFalse(geojson.exists())
        result = rusty_tiles.inspect_mesh(
            source, geojson=geojson, geojson_local=True, min_feature_length=1.0, jobs=1,
            callback=events.append,
        )
        self.assertIsInstance(result, rusty_tiles.InspectResult)
        self.assertTrue(result.geojson.samefile(geojson))
        self.assertEqual(result.cleanup_diagnostics, [])
        report = result.report
        self.assertEqual(report["operation"], "mesh_inspect")
        source_report = report["source"]
        # Three separate unindexed triangles: nothing is shared.
        self.assertEqual(source_report["triangles"], 3)
        self.assertEqual(source_report["components"], 3)
        self.assertEqual(source_report["positions"], 9)
        self.assertEqual(source_report["open"]["edges"], 9)
        self.assertEqual(source_report["open"]["loops"], 3)
        self.assertEqual(source_report["repeated_positions"]["positions"], 0)
        # The default inspection reads the source without capture: no forecast.
        self.assertEqual(report["schema_version"], 2)
        self.assertNotIn("forecast", report)
        self.assertNotIn("tree", report)
        self.assertEqual(report["geojson"]["open_loops"], 3)
        self.assertEqual(report["geojson"]["coordinates"], "local_east_north_metres")
        self.assertNotIn("path", report["geojson"])
        document = json.loads(geojson.read_text(encoding="utf-8"))
        self.assertEqual(document["type"], "FeatureCollection")
        self.assertIs(document["rustyTilesFrame"]["wgs84"], False)
        self.assertEqual(len(document["features"]), 3)
        for feature in document["features"]:
            (ring,) = feature["geometry"]["coordinates"]
            self.assertEqual(len(ring), 4)
            self.assertEqual(ring[0], ring[-1])
        self.assertTrue(result.summary[0].startswith("source: 3 triangles"))
        self.assertFalse(any(line.startswith("omission risk (an estimate") for line in result.summary))
        phases = {event.get("phase") for event in events}
        self.assertTrue({"inspect_stream", "inspect_vertices", "inspect_edges", "inspect_loops"} <= phases, phases)
        self.assertNotIn("capture", phases)
        # The forecast captures the source; its topology is the same.
        forecast = rusty_tiles.inspect_mesh(source, forecast=True, jobs=1)
        self.assertEqual(forecast.report["forecast"]["root"], "built")
        self.assertTrue(forecast.report["forecast"]["estimate"])
        self.assertEqual(forecast.report["source"], report["source"])
        self.assertTrue(any(line.startswith("omission risk (an estimate") for line in forecast.summary))
        with self.assertRaises(AttributeError):
            result.geojson = self.root / "redirected.geojson"
        # Deterministic: another worker count, without a GeoJSON, gives the same report.
        again = rusty_tiles.inspect_mesh(source, jobs=None)
        self.assertIsNone(again.geojson)
        report.pop("geojson")
        self.assertEqual(again.report, report)
        with self.assertRaises(rusty_tiles.OutputExistsError):
            rusty_tiles.inspect_mesh(source, geojson=geojson, geojson_local=True)
        rusty_tiles.inspect_mesh(source, geojson=geojson, geojson_local=True, force=True)
        with self.assertRaises(rusty_tiles.InvalidRequestError):
            rusty_tiles.inspect_mesh(source, geojson=self.root / "inspect.json", geojson_local=True)
        with self.assertRaises(rusty_tiles.InvalidRequestError):
            rusty_tiles.inspect_mesh(source, min_feature_length=-1.0)
        placed = rusty_tiles.inspect_mesh(
            source, geojson=self.root / "placed.geojson", anchor=(153.02, -27.47, 25.0),
        )
        self.assertEqual(placed.report["geojson"]["coordinates"], "wgs84")
        if CLI:
            completed = subprocess.run(
                [CLI, "--json", "mesh-inspect", "-i", str(source), "--jobs", "1"],
                check=True, capture_output=True, text=True,
            )
            self.assertEqual(json.loads(completed.stdout)["inspectReport"], report)

    def test_tiler_provisional_profiles_and_worker_scratch_choices_preserve_bytes(self):
        source = self.root / "profiles.glb"
        write_local_mesh(source)
        for profile in ("fast", "balanced", "quality", "lossless"):
            with self.subTest(profile=profile):
                result = rusty_tiles.mesh_to_tileset(
                    source, self.root / f"profile-{profile}.3tz", profile=profile, jobs=1,
                )
                self.assertEqual(result.report["profile"], profile)
                self.assertEqual(result.report["triangles"], 3)
        first = self.root / "one-worker.3tz"
        second = self.root / "auto-workers.3tz"
        scratch = self.root / "scratch"
        scratch.mkdir()
        a = rusty_tiles.mesh_to_tileset(source, first, jobs=1)
        b = rusty_tiles.mesh_to_tileset(source, second, jobs=None, scratch_dir=scratch)
        self.assertEqual(first.read_bytes(), second.read_bytes())
        self.assertEqual(a.report, b.report)
        self.assertEqual(list(scratch.iterdir()), [])
        self.assertGreaterEqual(b.diagnostics["leaf_delivery"]["jobs"], 1)
        self.assertEqual(a.report["coarse_mode"], "ideal")
        quick = rusty_tiles.mesh_to_tileset(
            source, self.root / "quick.3tz", jobs=1, coarse_mode="quick",
        )
        self.assertEqual(quick.report["coarse_mode"], "quick")
        with self.assertRaises(rusty_tiles.InvalidRequestError):
            rusty_tiles.mesh_to_tileset(source, self.root / "bad-mode.3tz", coarse_mode="fast")
        self.assertFalse((self.root / "bad-mode.3tz").exists())

    def test_tiler_source_crs_matches_the_cli_contract(self):
        source = self.root / "projected.glb"
        write_local_mesh(source)
        outputs = []
        for offset in ((14812000.0, -1384000.0, 100.0), [14812000, -1384000, 100]):
            output = self.root / f"crs-{len(outputs)}.3tz"
            result = rusty_tiles.mesh_to_tileset(
                source, output, jobs=1, source_crs="EPSG:3857", source_axes="y-up",
                source_offset=offset, height_offset=0.0,
            )
            report = result.report
            self.assertEqual(report["source_coordinates"], "source-crs")
            self.assertEqual(report["coordinates"], "wgs84-ecef")
            self.assertEqual(report["placement"]["kind"], "wgs84")
            self.assertEqual(report["source_crs"]["definition"], "EPSG:3857")
            self.assertEqual(report["source_crs"]["axes"], "y-up")
            self.assertEqual(report["source_crs"]["source_offset"], [14812000.0, -1384000.0, 100.0])
            self.assertEqual(len(report["root_transform"]), 16)
            outputs.append(output.read_bytes())
        self.assertEqual(outputs[0], outputs[1])
        offset_file = self.root / "projected_offset.txt"
        offset_file.write_text("E: 14812000\nN: -1384000\nA: 100\n")
        defaults = rusty_tiles.mesh_to_tileset(
            source, self.root / "crs-file.3tz", jobs=1, source_crs="EPSG:3857",
            source_offset_file=offset_file,
        )
        self.assertEqual(defaults.report["source_crs"]["axes"], "y-up")
        self.assertEqual(defaults.report["source_crs"]["height_offset_metres"], 0.0)
        self.assertEqual((self.root / "crs-file.3tz").read_bytes(), outputs[0])
        offset_file.write_text("E: 1\nN: 2\n")
        with self.assertRaises(rusty_tiles.InvalidRequestError):
            rusty_tiles.mesh_to_tileset(source, self.root / "bad.3tz", source_crs="EPSG:3857",
                                        source_offset_file=offset_file)
        local = rusty_tiles.mesh_to_tileset(source, self.root / "local.3tz", source_crs="local")
        self.assertNotIn("source_crs", local.report)

    def test_tiler_subset_bakes_part_of_the_source_as_the_cli_does(self):
        # Post-node centroids at x = 10.33, 13.33 and 16.33, glTF z = 3: region y = -z = -3.
        source = self.root / "subset.glb"
        write_local_mesh(source)
        events = []
        result = rusty_tiles.mesh_to_tileset(
            source, self.root / "subset-bbox.3tz", jobs=1, bbox=(10, -4, 14, -2),
            callback=events.append,
        )
        subset = result.report["subset"]
        self.assertEqual((subset["region"], subset["coordinates"]), ("bbox", "local"))
        self.assertEqual(subset["axes"], ["x", "-z"])
        self.assertEqual((subset["source_triangles"], subset["kept_triangles"]), (3, 2))
        self.assertEqual(result.report["triangles"], 2)
        self.assertEqual(subset["extent"], [10.0, -3.0, 14.0, -3.0])
        self.assertGreater(result.diagnostics["memory"]["capture_subset_bytes"], 0)
        steps = {event.get("phase") for event in events}
        self.assertIn("capture_select", steps)
        polygon = self.root / "subset.geojson"
        polygon.write_text(json.dumps({"type": "Feature", "properties": {}, "geometry": {
            "type": "Polygon", "coordinates": [[[12, -4], [20, -4], [20, -2], [12, -2], [12, -4]]]}}))
        result = rusty_tiles.mesh_to_tileset(source, self.root / "subset-polygon.3tz", jobs=1,
                                             polygon=polygon)
        self.assertEqual(result.report["subset"]["kept_triangles"], 2)
        self.assertEqual((result.report["subset"]["polygons"], result.report["subset"]["rings"]), (1, 1))
        # A region keeping nothing, a bad region and an unsupported GeoJSON type are request
        # errors that publish nothing.
        line = self.root / "line.geojson"
        line.write_text(json.dumps({"type": "LineString", "coordinates": [[0, 0], [1, 1]]}))
        for name, keywords, message in [
            ("empty", {"bbox": (100, 100, 101, 101)}, "keeps no source triangle"),
            ("inverted", {"bbox": (14, -4, 10, -2)}, "minx < maxx"),
            ("both", {"bbox": (10, -4, 14, -2), "polygon": polygon}, "only one"),
            ("line", {"polygon": line}, "LineString is not supported"),
        ]:
            output = self.root / f"subset-{name}.3tz"
            with self.subTest(name=name):
                with self.assertRaisesRegex(rusty_tiles.InvalidRequestError, message):
                    rusty_tiles.mesh_to_tileset(source, output, jobs=1, **keywords)
                self.assertFalse(output.exists())
        # Tuple conversion, as for anchor: a wrong length or a non-tuple.
        with self.assertRaises(ValueError):
            rusty_tiles.mesh_to_tileset(source, self.root / "x.3tz", bbox=(1, 2, 3))
        with self.assertRaises(TypeError):
            rusty_tiles.mesh_to_tileset(source, self.root / "x.3tz", bbox="abcd")
        if CLI:
            # The CLI gives the same report and archive.
            cli_output = self.root / "subset-cli.3tz"
            envelope = json.loads(subprocess.run(
                [CLI, "--json", "mesh", "-i", str(source), "-o", str(cli_output), "--jobs", "1",
                 "--bbox", "10", "-4", "14", "-2"],
                capture_output=True, check=True, timeout=300).stdout)
            self.assertEqual(envelope["tilerReport"]["subset"], subset)
            self.assertEqual(cli_output.read_bytes(), (self.root / "subset-bbox.3tz").read_bytes())

    def test_tiler_python_request_errors_precede_source_io_and_callbacks(self):
        source = self.root / "missing.glb"
        output = self.root / "invalid.3tz"
        output.write_bytes(b"previous")
        events = []
        for options in (
            {"profile": "unknown"}, {"jobs": 0}, {"jobs": -1}, {"jobs": 2**128},
            {"orientation_xyzw": (0, 0, 0, 1)}, {"scene_offset": (0, 0, 0)},
            {"anchor": (153, -27, 0), "orientation_xyzw": (0, 0, 0, 2)},
            {"source_crs": "auto", "source_axes": "y-up", "height_offset": 0.0},
            {"source_crs": "EPSG:3857", "source_offset": (1.0, 2.0),
             "source_offset_file": "offset.txt"},
            {"source_offset_file": "offset.txt"},
            {"source_crs": "EPSG:3857", "source_axes": "z-up", "height_offset": 0.0},
            {"source_crs": "EPSG:3857", "source_axes": "y-up", "height_offset": 0.0,
             "source_offset": (1.0,)},
            {"source_axes": "xyz"}, {"source_offset": (1.0, 2.0)}, {"height_offset": 0.0},
            {"source_crs": "EPSG:3857", "source_axes": "y-up", "height_offset": 0.0,
             "anchor": (153, -27, 0)},
        ):
            with self.subTest(options=options):
                with self.assertRaises(rusty_tiles.InvalidRequestError) as caught:
                    rusty_tiles.mesh_to_tileset(source, output, force=True,
                                                callback=events.append, **options)
                self.assertEqual(caught.exception.kind, "invalid_request")
                self.assertEqual(output.read_bytes(), b"previous")
                self.assertEqual(events, [])
        for jobs in (True, False, "auto", 1.0):
            with self.subTest(jobs=jobs), self.assertRaises(TypeError):
                rusty_tiles.mesh_to_tileset(source, output, jobs=jobs)
        for keyword, value in (
            ("leaf_triangles", 1), ("root_proxy_triangles", 1),
            ("max_proxy_error_metres", 1), ("source_offset", "1 2"),
            ("texture_format", "jpeg"), ("explicit", True),
        ):
            with self.subTest(keyword=keyword), self.assertRaises(TypeError):
                rusty_tiles.mesh_to_tileset(source, output, **{keyword: value})
        with self.assertRaises(TypeError):
            rusty_tiles.mesh_to_tileset(source, output, callback=42)

    def test_tiler_output_is_3tz_only_and_preserves_existing_entry(self):
        source = self.root / "missing.glb"
        for suffix in (".zip", ".3dtiles.zip", ".glb", ""):
            output = self.root / ("invalid" + suffix)
            output.write_bytes(b"prior")
            with self.subTest(suffix=suffix), self.assertRaises(rusty_tiles.InvalidRequestError) as caught:
                rusty_tiles.mesh_to_tileset(source, output, force=True)
            self.assertEqual(caught.exception.kind, "invalid_request")
            self.assertEqual(output.read_bytes(), b"prior")

    def test_tiler_memory_budget_matrix_matches_the_core_rules_before_source_io(self):
        source = self.root / "missing.glb"
        output = self.root / "budget.3tz"
        output.write_bytes(b"previous")
        events = []
        integers = lambda row: re.fullmatch(r"-?\d+", row["text"])
        invalid = BUDGET_MATRIX["invalid"]
        self.assertGreaterEqual(len([row for row in invalid if integers(row)]), 4)
        for row in invalid:
            text = row["text"]
            with self.subTest(text=text):
                if integers(row):
                    # Zero, negative and overflowing integers are core refusals.
                    with self.assertRaises(rusty_tiles.InvalidRequestError) as caught:
                        rusty_tiles.mesh_to_tileset(
                            source, output, force=True, callback=events.append,
                            memory_budget_bytes=int(text))
                    self.assertEqual(caught.exception.kind, "invalid_request")
                    self.assertIn("memory budget", str(caught.exception))
                else:
                    # Python takes integers only: suffix text is a type error.
                    with self.assertRaises(TypeError):
                        rusty_tiles.mesh_to_tileset(
                            source, output, force=True, callback=events.append,
                            memory_budget_bytes=text)
                self.assertEqual(output.read_bytes(), b"previous")
                self.assertEqual(events, [])
        for value in (True, False, 1.0, 2.5, b"1", [1], "1"):
            with self.subTest(value=value), self.assertRaises(TypeError):
                rusty_tiles.mesh_to_tileset(source, output, memory_budget_bytes=value)
        for row in BUDGET_MATRIX["valid"]:
            if not re.fullmatch(r"\d+", row["text"]):
                continue
            with self.subTest(valid=row["text"]):
                # Accepted: the run proceeds to the source, which is missing.
                with self.assertRaises(rusty_tiles.TilesIOError):
                    rusty_tiles.mesh_to_tileset(
                        source, output, force=True, memory_budget_bytes=int(row["bytes"]))
        # An invalid budget is refused ahead of an output that fails its own rules.
        with self.assertRaises(rusty_tiles.InvalidRequestError) as caught:
            rusty_tiles.mesh_to_tileset(source, self.root / "x.txt", memory_budget_bytes=0)
        self.assertIn("memory budget", str(caught.exception))
        # The coarse-tile selector is gone: it is not a keyword any more.
        with self.assertRaises(TypeError):
            rusty_tiles.mesh_to_tileset(source, output, _lod="hlod")

    def test_tiler_budget_ignores_overridable_int_methods_and_checks_before_any_file(self):
        class Liar(int):
            """An int whose Python-level conversions all claim a valid budget."""
            def __str__(self):
                return "2147483648"
            __repr__ = __str__
            def __index__(self):
                return 2147483648
            def __int__(self):
                return 2147483648
            def __format__(self, spec):
                return "2147483648"

        source = self.root / "missing.glb"
        output = self.root / "liar.3tz"
        for value in (-1, 0, 2**64, 2**200):
            with self.subTest(value=value):
                with self.assertRaises(rusty_tiles.InvalidRequestError) as caught:
                    rusty_tiles.mesh_to_tileset(source, output,
                                                memory_budget_bytes=Liar(value))
                self.assertIn("memory budget", str(caught.exception))
        # A genuine value in a subclass is still accepted and reaches the (missing) source.
        with self.assertRaises(rusty_tiles.TilesIOError):
            rusty_tiles.mesh_to_tileset(source, output, memory_budget_bytes=Liar(2 << 30))
        # The request is refused before the offset file is read: the missing offset file
        # would otherwise be an I/O error.
        missing_offset = self.root / "no-such-offset.txt"
        with self.assertRaises(rusty_tiles.InvalidRequestError) as caught:
            rusty_tiles.mesh_to_tileset(
                source, output, source_crs="EPSG:3857",
                source_offset_file=missing_offset, memory_budget_bytes=0)
        self.assertEqual(caught.exception.kind, "invalid_request")
        self.assertIn("memory budget", str(caught.exception))
        # With a valid budget the offset file is read, so the same call is an I/O error.
        with self.assertRaises(rusty_tiles.TilesError) as caught:
            rusty_tiles.mesh_to_tileset(
                source, output, source_crs="EPSG:3857", source_offset_file=missing_offset,
                memory_budget_bytes=2 << 30)
        self.assertNotIsInstance(caught.exception, rusty_tiles.InvalidRequestError)
        self.assertFalse(output.exists())

    def test_tiler_report_path_writes_the_run_report_and_keeps_the_archive(self):
        source = self.root / "grid.glb"
        write_grid_mesh(source)
        plain = self.root / "plain.3tz"
        reported = self.root / "reported.3tz"
        report_path = self.root / "run.json"
        rusty_tiles.mesh_to_tileset(source, plain, jobs=1)
        result = rusty_tiles.mesh_to_tileset(source, reported, jobs=1, report_path=report_path)
        self.assertEqual(plain.read_bytes(), reported.read_bytes())
        report = json.loads(report_path.read_text())
        self.assertEqual((report["schema"], report["schema_version"], report["status"]),
                         ("rusty_tiles_mesh_run_report", 1, "succeeded"))
        self.assertEqual([stage["stage"] for stage in report["stages"]],
                         ["capture", "leaf_build", "hlod_incidence", "hlod_geometry", "archive"])
        self.assertEqual(report["tilerReport"]["tiles"], result.report["tiles"])
        geometry = report["stages"][3]["facts"]
        self.assertEqual(geometry["omitted_by_depth"], result.diagnostics["hlod"]["omitted_by_depth"])
        self.assertTrue(geometry["walk_utilisation"]["by_depth"])
        # A report path that names the output is refused before the source is read.
        with self.assertRaises(rusty_tiles.InvalidRequestError):
            rusty_tiles.mesh_to_tileset(source, self.root / "x.3tz", jobs=1,
                                        report_path=self.root / "x.3tz")

    def test_tiler_hlod_installed_run_reports_budget_and_keeps_callback_semantics(self):
        source = self.root / "grid.glb"
        write_grid_mesh(source)
        events = []
        output = self.root / "hlod.3tz"

        def observe(event):
            self.assertFalse(output.exists(), "required callback ran after installation")
            events.append(event)

        result = rusty_tiles.mesh_to_tileset(
            source, output, jobs=1, memory_budget_bytes=2 << 30, callback=observe)
        budget = result.diagnostics["memory"]["budget"]
        self.assertEqual((budget["requested_bytes"], budget["resolved_bytes"], budget["source"]),
                         (2 << 30, 2 << 30, "explicit"))
        self.assertGreater(result.diagnostics["memory"]["minimum_bytes"], 0)
        self.assertGreater(result.diagnostics["hlod"]["tiles"], 0)
        self.assertGreater(result.report["tiles"], result.report["leaves"])
        # The removed legacy report fields are not in the installed result.
        self.assertNotIn("proxy_bake", result.diagnostics)
        self.assertEqual(set(result.diagnostics["phase_seconds"]),
                         {"capture", "leaf_build", "hlod_incidence", "hlod_geometry", "archive"})
        with zipfile.ZipFile(output) as archive:
            self.assertEqual(result.report, json.loads(archive.read("conversion.json")))
        self.assertTrue(any(event.get("phase") == "hlod_geometry" for event in events))
        self.assertTrue(any(event.get("phase") == "ready_to_publish" for event in events))
        # The archive validates as HLOD whatever its labels say (the S5 profile requirement).
        checked = rusty_tiles.validate(output, expect_profile="hlod")
        # Without source normals no coarse tile publishes NORMAL: nothing to compare, no warning.
        self.assertEqual(checked["interfaceCensus"]["coarseNormals"]["tiles"], 0)
        self.assertNotIn("warnings", checked)
        # An unset budget resolves the documented default and never exceeds 4 GiB.
        defaulted = rusty_tiles.mesh_to_tileset(source, self.root / "default.3tz", jobs=1)
        default_budget = defaulted.diagnostics["memory"]["budget"]
        self.assertIsNone(default_budget["requested_bytes"])
        self.assertLessEqual(default_budget["resolved_bytes"], 4 << 30)
        self.assertIn(default_budget["source"],
                      ("default_ceiling", "default_headroom", "default_undetected"))
        # A budget is a ceiling on admission, never an input to the output.
        self.assertEqual(output.read_bytes(), (self.root / "default.3tz").read_bytes())
        # A callback exception still wins before publication, and nothing is installed.
        failure = RuntimeError("hlod callback")

        def fail(event):
            if event.get("phase") == "hlod_geometry":
                raise failure

        aborted = self.root / "aborted.3tz"
        with self.assertRaises(RuntimeError) as caught:
            rusty_tiles.mesh_to_tileset(source, aborted, jobs=1, callback=fail)
        self.assertIs(caught.exception, failure)
        self.assertFalse(aborted.exists())
        # Below the stage minimum the run is a typed resource refusal that publishes nothing.
        refused = self.root / "refused.3tz"
        with self.assertRaises(rusty_tiles.ResourceLimitError) as caught:
            rusty_tiles.mesh_to_tileset(source, refused, jobs=1, memory_budget_bytes=1 << 20)
        self.assertEqual(caught.exception.kind, "resource_limit")
        self.assertFalse(refused.exists())
        self.assertFalse(any(path.name.startswith(".tiles-") for path in self.root.iterdir()))

    @unittest.skipUnless(CLI, "set RUSTY_TILES_BIN for CLI/Python parity")
    def test_tiler_cli_and_python_agree_on_hlod_archive_and_reports(self):
        source = self.root / "parity.glb"
        write_grid_mesh(source)
        cli_output = self.root / "cli.3tz"
        completed = subprocess.run(
            [CLI, "--json", "mesh", "-i", str(source), "-o", str(cli_output),
             "--jobs", "1", "--memory-budget", "2GiB"],
            capture_output=True, check=True, timeout=300)
        envelope = json.loads(completed.stdout)
        python = rusty_tiles.mesh_to_tileset(
            source, self.root / "python.3tz", jobs=1, memory_budget_bytes=2 << 30)
        self.assertEqual((self.root / "python.3tz").read_bytes(), cli_output.read_bytes())
        self.assertEqual(python.report, envelope["tilerReport"])
        with zipfile.ZipFile(cli_output) as archive:
            self.assertEqual(envelope["tilerReport"], json.loads(archive.read("conversion.json")))
            members = sorted(archive.namelist())
        with zipfile.ZipFile(self.root / "python.3tz") as archive:
            self.assertEqual(sorted(archive.namelist()), members)
        self.assertTrue(any(name.endswith(".glb") for name in members))
        # Diagnostics are runtime facts (times, scratch paths); the budget and the stage plan
        # they report are not.
        # (detected headroom moves between two processes, so only the declared parts compare.)
        budget = {key: python.diagnostics["memory"]["budget"][key]
                  for key in ("requested_bytes", "resolved_bytes", "source")}
        self.assertEqual(budget, {key: envelope["diagnostics"]["memory"]["budget"][key]
                                  for key in budget})
        self.assertEqual(budget, {"requested_bytes": 2 << 30, "resolved_bytes": 2 << 30,
                                  "source": "explicit"})
        for key in ("minimum_bytes", "capture_minimum_bytes", "leaf_minimum_bytes",
                    "archive_minimum_bytes"):
            self.assertEqual(python.diagnostics["memory"][key], envelope["diagnostics"]["memory"][key], key)
        self.assertEqual(python.diagnostics["memory"]["hlod"]["minimum_bytes"],
                         envelope["diagnostics"]["memory"]["hlod"]["minimum_bytes"])
        self.assertEqual(python.diagnostics["hlod"]["tiles"], envelope["diagnostics"]["hlod"]["tiles"])
        self.assertEqual(python.diagnostics["archive_bytes"], envelope["diagnostics"]["archive_bytes"])
        # Both validate the same way under the HLOD profile requirement.
        checked = subprocess.run([CLI, "--json", "validate", str(cli_output), "--expect-profile", "hlod"],
                                 capture_output=True, check=True, timeout=300)
        self.assertTrue(json.loads(checked.stdout)["ok"])

    def test_tiler_weld_merges_near_repeats_and_uses_original_source_error(self):
        # Two triangles meeting along an edge whose second copy sits 1 mm away.
        source = self.root / "weld.glb"
        points = [(0, 0, 0), (1, 0, 0), (0, 0, -1), (1.001, 0, 0), (1, 0, -1), (0.001, 0, -1)]
        payload = b"".join(struct.pack("<3f", *point) for point in points)
        document = {
            "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}],
            "nodes": [{"mesh": 0}],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
            "buffers": [{"byteLength": len(payload)}],
            "bufferViews": [{"buffer": 0, "byteLength": len(payload)}],
            "accessors": [{"bufferView": 0, "componentType": 5126, "count": 6, "type": "VEC3",
                           "min": [0, 0, -1], "max": [1.001, 0, 0]}],
        }
        encoded = json.dumps(document, separators=(",", ":")).encode()
        encoded += b" " * (-len(encoded) % 4)
        source.write_bytes(struct.pack("<III", 0x46546C67, 2, 28 + len(encoded) + len(payload))
                           + struct.pack("<II", len(encoded), 0x4E4F534A) + encoded
                           + struct.pack("<II", len(payload), 0x004E4942) + payload)
        plain = rusty_tiles.mesh_to_tileset(source, self.root / "weld-plain.3tz", jobs=1)
        self.assertNotIn("weld", plain.report)
        events = []
        result = rusty_tiles.mesh_to_tileset(source, self.root / "weld.3tz", jobs=1,
                                             weld_epsilon=0.01, callback=events.append)
        weld = result.report["weld"]
        self.assertEqual((weld["epsilon_m"], weld["join_primitives"]), (0.01, "none"))
        self.assertEqual((weld["vertices"], weld["merged_vertices"], weld["moved_vertices"]),
                         (6, 2, 2))
        self.assertEqual((weld["classes"], weld["largest_class"]), (2, 2))
        self.assertTrue(0.0009 < weld["max_displacement_m"] < 0.0011, weld)
        self.assertEqual(weld["geometric_error_term_m"], 0.)
        self.assertGreater(result.diagnostics["memory"]["capture_weld_bytes"], 0)
        self.assertIn("capture_weld", {event.get("phase") for event in events})
        # Exact repeats only at 0: nothing within a millimetre is merged.
        exact = rusty_tiles.mesh_to_tileset(source, self.root / "weld-exact.3tz", jobs=1,
                                            join_primitives="same-material")
        self.assertEqual(exact.report["weld"]["merged_vertices"], 0)
        self.assertEqual(exact.report["weld"]["join_primitives"], "same-material")
        inspected = rusty_tiles.inspect_mesh(source, weld_epsilon=0.01)
        self.assertEqual(inspected.report["weld"], weld)
        self.assertNotIn("weld", rusty_tiles.inspect_mesh(source).report)
        for name, keywords, message in [
            ("negative", {"weld_epsilon": -1.0}, "finite"),
            ("nan", {"weld_epsilon": float("nan")}, "finite"),
            ("mode", {"join_primitives": "all"}, "same-material"),
        ]:
            output = self.root / f"weld-{name}.3tz"
            with self.subTest(name=name):
                with self.assertRaisesRegex(rusty_tiles.InvalidRequestError, message):
                    rusty_tiles.mesh_to_tileset(source, output, jobs=1, **keywords)
                self.assertFalse(output.exists())
        if CLI:
            cli_output = self.root / "weld-cli.3tz"
            envelope = json.loads(subprocess.run(
                [CLI, "--json", "mesh", "-i", str(source), "-o", str(cli_output), "--jobs", "1",
                 "--weld-epsilon", "0.01"],
                capture_output=True, check=True, timeout=300).stdout)
            self.assertEqual(envelope["tilerReport"]["weld"], weld)
            self.assertEqual(cli_output.read_bytes(), (self.root / "weld.3tz").read_bytes())

    def test_tiler_documented_signatures_name_only_installed_parameters(self):
        installed = set(inspect.signature(rusty_tiles.mesh_to_tileset).parameters)
        documented = {"input", "output", "profile", "coarse_mode", "jobs", "scratch_dir",
                      "memory_budget_bytes",
                      "anchor", "orientation_xyzw", "scene_offset", "source_crs", "source_axes",
                      "source_offset", "source_offset_file", "height_offset", "bbox", "polygon",
                      "weld_epsilon", "join_primitives", "force", "callback",
                      "report_path"}
        self.assertEqual(installed, documented)
        shown = io.StringIO()
        with contextlib.redirect_stdout(shown):
            help(rusty_tiles.mesh_to_tileset)
        self.assertIn("memory_budget_bytes", shown.getvalue())
        for removed in ("_lod", "h17", "H17"):
            self.assertNotIn(removed, shown.getvalue())
        with self.assertRaises(TypeError):
            rusty_tiles.mesh_to_tileset(self.root / "x.glb", self.root / "x.3tz", _memory_budget_bytes=1)
        for name in ("docs/MESH.md", "bindings/python/README.md"):
            text = (ROOT / name).read_text(encoding="utf-8")
            self.assertNotIn("_lod", text, name)
            self.assertNotIn("_memory_budget_bytes", text, name)
            signature = re.search(r"mesh_to_tileset\(input, output, \*,([^)]*)\)", text, re.S)
            self.assertIsNotNone(signature, name)
            names = re.findall(r"(\w+)=", signature.group(1))
            self.assertEqual(set(names), documented - {"input", "output"}, name)

    def test_tiler_typed_source_failures_and_conflict_preserve_destination(self):
        source = self.root / "source.glb"
        output = self.root / "existing.3tz"
        output.write_bytes(b"previous")
        with self.assertRaises(rusty_tiles.TilesIOError) as caught:
            rusty_tiles.mesh_to_tileset(source, output, force=True, jobs=1)
        self.assertEqual(caught.exception.kind, "io")
        source.write_bytes(b"invalid glTF")
        with self.assertRaises(rusty_tiles.DataError) as caught:
            rusty_tiles.mesh_to_tileset(source, output, force=True, jobs=1)
        self.assertEqual(caught.exception.kind, "invalid_input")
        write_local_mesh(source, extras=True)
        with self.assertRaises(rusty_tiles.UnsupportedError) as caught:
            rusty_tiles.mesh_to_tileset(source, output, force=True, jobs=1)
        self.assertEqual(caught.exception.kind, "unsupported")
        write_local_mesh(source)
        with self.assertRaises(rusty_tiles.OutputExistsError) as caught:
            rusty_tiles.mesh_to_tileset(source, output, jobs=1)
        self.assertEqual(caught.exception.kind, "output_conflict")
        self.assertEqual(output.read_bytes(), b"previous")
        result = rusty_tiles.mesh_to_tileset(source, output, force=True, jobs=1)
        with zipfile.ZipFile(result.output) as archive:
            self.assertEqual(result.report, json.loads(archive.read("conversion.json")))

    def test_tiler_callbacks_keep_the_original_winning_exception_before_publication(self):
        source = self.root / "callback.glb"
        write_local_mesh(source)
        observed = []
        rusty_tiles.mesh_to_tileset(source, self.root / "baseline.3tz", jobs=1,
                                    callback=observed.append)
        self.assertTrue(observed)
        self.assertTrue(any(event.get("phase") == "ready_to_publish" for event in observed))
        for final in (False, True):
            for replace in (False, True):
                output = self.root / f"abort-{final}-{replace}.3tz"
                if replace:
                    output.write_bytes(b"original")
                failure = RuntimeError(f"tiler callback {final}/{replace}")

                def fail(event):
                    if not final or event.get("phase") == "ready_to_publish":
                        raise failure

                with self.assertRaises(RuntimeError) as caught:
                    rusty_tiles.mesh_to_tileset(source, output, jobs=1, force=replace,
                                                callback=fail)
                self.assertIs(caught.exception, failure)
                self.assertEqual(output.read_bytes() if replace else output.exists(),
                                 b"original" if replace else False)
        self.assertFalse(any(path.name.startswith(".tiles-") for path in self.root.iterdir()))

    def test_tiler_placement_and_callback_cwd_changes_use_bound_output(self):
        source = self.root / "placed.glb"
        write_local_mesh(source)
        other = self.root / "other"
        other.mkdir()
        scratch = self.root / "scratch"
        scratch.mkdir()
        original_cwd = Path.cwd()
        try:
            os.chdir(self.root)

            def move_cwd(event):
                os.chdir(other)

            result = rusty_tiles.mesh_to_tileset(
                Path("placed.glb"), Path("bound.3tz"), jobs=1,
                scratch_dir=Path("scratch"),
                anchor=(153, -27, 25), orientation_xyzw=(0, 0, 0, 1 + 1e-13),
                scene_offset=(10, 2, -5), callback=move_cwd,
            )
        finally:
            os.chdir(original_cwd)
        self.assertTrue(result.output.samefile(self.root / "bound.3tz"))
        self.assertFalse((other / "bound.3tz").exists())
        self.assertEqual(list(scratch.iterdir()), [])
        placement = result.report["placement"]
        self.assertEqual(placement["kind"], "wgs84")
        self.assertEqual(placement["anchor_degrees_metres"], [153, -27, 25])
        self.assertEqual(placement["orientation_xyzw"], [0, 0, 0, 1])
        self.assertEqual(placement["scene_offset_metres"], [10, 2, -5])
        with zipfile.ZipFile(result.output) as archive:
            transform = json.loads(archive.read("tileset.json"))["root"]["transform"]
            self.assertEqual(len(transform), 16)
            self.assertEqual(result.report["root_transform"], transform)
        self.assertEqual(result.report["coordinates"], "wgs84-ecef")

    def test_r2_imagery_pyramid_is_not_a_python_capability(self):
        self.assertFalse(hasattr(rusty_tiles, "raster_to_pyramid"))
        self.assertFalse(hasattr(rusty_tiles, "RasterRequest"))
        self.assertFalse(hasattr(rusty_tiles, "RasterDisplay"))
        self.assertTrue(callable(rusty_tiles.raster_tile_to_directory))

    def test_d1_native_capability_is_explicit_and_leaves_no_output(self):
        output = self.root / "d1-raster"
        events = []
        with self.assertRaises(rusty_tiles.UnsupportedError) as caught:
            rusty_tiles.raster_tile_to_directory(
                ROOT / "tests/fixtures/d1-rgb.tif", output,
                zoom=3, x=5, y=2, callback=events.append,
            )
        self.assertEqual(caught.exception.kind, "unsupported")
        self.assertIn("native-geospatial", str(caught.exception))
        self.assertIsNone(caught.exception.recovery)
        self.assertFalse(output.exists())
        self.assertEqual(events, [])

    def test_directory_replace_default_wheel_preserves_old_entry(self):
        output = self.root / "existing-raster"
        output.mkdir()
        (output / "old").write_bytes(b"original")
        with self.assertRaises(rusty_tiles.UnsupportedError) as caught:
            rusty_tiles.raster_tile_to_directory(
                ROOT / "tests/fixtures/d1-rgb.tif", output,
                zoom=3, x=5, y=2, force=True,
            )
        self.assertIsNone(caught.exception.recovery)
        self.assertEqual((output / "old").read_bytes(), b"original")
        self.assertEqual(list(output.iterdir()), [output / "old"])

    def test_d1_invalid_request_precedes_capability(self):
        with self.assertRaises(rusty_tiles.InvalidRequestError) as caught:
            rusty_tiles.raster_tile_to_directory(
                ROOT / "tests/fixtures/d1-rgb.tif", self.root / "invalid-d1",
                zoom=25, x=0, y=0,
            )
        self.assertEqual(caught.exception.kind, "invalid_request")

    def setUp(self):
        self.work = tempfile.TemporaryDirectory()
        self.addCleanup(self.work.cleanup)
        self.root = Path(self.work.name)

    def test_vector_geojson_options_progress_reuse_and_atomic_failure(self):
        source = self.root / "features.geojson"
        source.write_text(json.dumps({"type": "FeatureCollection", "features": [
            {"type": "Feature", "id": i, "properties": {"keep": i, "name": str(i)},
             "geometry": {"type": "Point", "coordinates": [i, i, 7]}}
            for i in range(4)
        ]}))
        events = []
        output = self.root / "vectors.3tz"
        options = dict(source_crs="local", where_clause="keep >= 1", fields=["name"],
                       max_features=1, lod_levels=1, reproducible=True, jobs=2,
                       quantize=True, meshopt=True)
        result = rusty_tiles.vector_to_3tz(source, output, callback=events.append, **options)
        self.assertEqual(result.report["features"], 3)
        self.assertTrue(rusty_tiles.validate(output)["ok"])
        self.assertTrue(any(e["event"] == "progress" for e in events))
        reused = rusty_tiles.vector_to_3tz(
            source, self.root / "reused.3tz", reuse_tileset=output, **options,
        )
        self.assertEqual(reused.report["reuse"]["rebuiltContents"], 0)
        self.assertGreater(reused.report["reuse"]["reusedContents"], 0)
        self.assertTrue(rusty_tiles.validate(reused.output)["ok"])
        before = output.read_bytes()
        with self.assertRaises(rusty_tiles.OutputExistsError):
            rusty_tiles.vector_to_3tz(source, output, **options)
        source.write_text('{"type":"FeatureCollection","features":[')
        with self.assertRaises(rusty_tiles.DataError):
            rusty_tiles.vector_to_3tz(source, output, force=True, **options)
        self.assertEqual(output.read_bytes(), before)

    def test_vector_callback_failure_aborts_skip_invalid_and_preserves_output(self):
        source = self.root / "callback.geojson"
        source.write_text(json.dumps({"type": "FeatureCollection", "features": [
            {"type": "Feature", "properties": {},
             "geometry": {"type": "Point", "coordinates": [1, 2, 3]}}
        ]}))
        output = self.root / "callback.3tz"
        output.write_bytes(b"existing output")
        marker = RuntimeError("vector observer fault")

        def fail(_event):
            raise marker

        with self.assertRaises(RuntimeError) as raised:
            rusty_tiles.vector_to_3tz(source, output, source_crs="local",
                                     skip_invalid=True, force=True, callback=fail)
        self.assertIs(raised.exception, marker)
        self.assertEqual(output.read_bytes(), b"existing output")
        self.assertEqual(list(self.root.glob(".vector-work-*")), [])

    def test_vector_geopackage_readonly_height_and_layer_selection(self):
        source = self.root / "survey.gpkg"
        with closing(sqlite3.connect(source)) as db, db:
            db.executescript("""
                PRAGMA application_id=1196444487;
                CREATE TABLE gpkg_spatial_ref_sys(srs_name TEXT,srs_id INTEGER PRIMARY KEY,
                  organization TEXT,organization_coordsys_id INTEGER,definition TEXT,description TEXT);
                INSERT INTO gpkg_spatial_ref_sys VALUES('WGS 84',4326,'EPSG',4326,
                  'GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433],AUTHORITY["EPSG","4326"]]','');
                CREATE TABLE gpkg_contents(table_name TEXT PRIMARY KEY,data_type TEXT,
                  identifier TEXT,description TEXT,last_change TEXT,min_x REAL,min_y REAL,
                  max_x REAL,max_y REAL,srs_id INTEGER);
                INSERT INTO gpkg_contents(table_name,data_type,identifier,srs_id)
                  VALUES('survey','features','survey',4326);
                CREATE TABLE gpkg_geometry_columns(table_name TEXT,column_name TEXT,
                  geometry_type_name TEXT,srs_id INTEGER,z INTEGER,m INTEGER);
                INSERT INTO gpkg_geometry_columns VALUES('survey','geom','POINT',4326,1,0);
                CREATE TABLE survey(fid INTEGER PRIMARY KEY,geom BLOB,name TEXT);
            """)
            geometry = b"GP\x00\x01" + struct.pack("<iBI3d", 4326, 1, 1001, 0, 0, 123)
            db.execute("INSERT INTO survey VALUES(7,?,'height')", (geometry,))
        before = source.read_bytes()
        output = self.root / "survey.3tz"
        result = rusty_tiles.vector_to_3tz(
            source, output, layers=["survey"], height_offset=7,
        )
        self.assertEqual(result.report["features"], 1)
        self.assertEqual(result.report["layers"][0]["heightMode"], "explicit offset")
        self.assertTrue(rusty_tiles.validate(output)["ok"])
        with zipfile.ZipFile(output) as archive:
            tileset = json.loads(archive.read("tileset.json"))
        self.assertAlmostEqual(tileset["root"]["transform"][12], 6378137 + 130, delta=0.001)
        self.assertEqual(source.read_bytes(), before)
        self.assertFalse(Path(str(source) + "-wal").exists())

    @unittest.skipUnless(os.environ.get("RUSTY_TILES_BIN"), "CLI required for paired vector acceptance")
    def test_vector_cli_python_published_geometry_metadata_height_and_defaults(self):
        sys.path.insert(0, str(ROOT / "tests"))
        from vector_fidelity_oracle import check_source, decode, ecef
        source = self.root / "paired.geojson"
        source.write_text(json.dumps(dict(type="FeatureCollection", features=[
            dict(type="Feature", id=7, properties=dict(name="height", integer=2**60+3,
                 missing=None, tags=[1, None, "x"]),
                 geometry=dict(type="Point", coordinates=[9.001, 1.002, 17]))])))
        # The GeoPackage fixture from the adjacent test is authored independently
        # with sqlite/WKB, and keeps an explicit horizontal-CRS height offset.
        gpkg = self.root / "paired.gpkg"
        with closing(sqlite3.connect(gpkg)) as db, db:
            db.executescript("""
                PRAGMA application_id=1196444487;
                CREATE TABLE gpkg_spatial_ref_sys(srs_name TEXT,srs_id INTEGER PRIMARY KEY,
                  organization TEXT,organization_coordsys_id INTEGER,definition TEXT,description TEXT);
                INSERT INTO gpkg_spatial_ref_sys VALUES('WGS 84',4326,'EPSG',4326,
                  'GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433],AUTHORITY["EPSG","4326"]]','');
                CREATE TABLE gpkg_contents(table_name TEXT PRIMARY KEY,data_type TEXT,
                  identifier TEXT,description TEXT,last_change TEXT,min_x REAL,min_y REAL,
                  max_x REAL,max_y REAL,srs_id INTEGER);
                INSERT INTO gpkg_contents(table_name,data_type,identifier,srs_id)
                  VALUES('survey','features','survey',4326);
                CREATE TABLE gpkg_geometry_columns(table_name TEXT,column_name TEXT,
                  geometry_type_name TEXT,srs_id INTEGER,z INTEGER,m INTEGER);
                INSERT INTO gpkg_geometry_columns VALUES('survey','geom','GEOMETRY',4326,1,0);
                CREATE TABLE survey(fid INTEGER PRIMARY KEY,geom BLOB,name TEXT);
            """)
            db.execute("INSERT INTO survey VALUES(7,?,'height')",
                       (b"GP\x00\x01" + struct.pack("<iBI3d", 4326, 1, 1001, 0, 0, 123),))
        for path, layer, properties, position in [
            (source, "paired", dict(name="height", integer=2**60+3, missing=None, tags='[1,null,"x"]'), ecef(9.001,1.002,24)),
            (gpkg, "survey", dict(name="height"), ecef(0,0,130))]:
            with self.subTest(source=path.suffix):
                options = dict(source_crs="EPSG:4326", height_offset=7, list_fields="json",
                               quantize=True, meshopt=True, jobs=2, reproducible=True)
                output = self.root / (path.suffix[1:]+"-python.3tz")
                result = rusty_tiles.vector_to_3tz(path, output, **options)
                cli = self.root / (path.suffix[1:]+"-cli.3tz")
                run = subprocess.run([os.environ["RUSTY_TILES_BIN"], "vector", "-i", str(path),
                    "-o", str(cli), "--sourceCrs", "EPSG:4326", "--heightOffset", "7",
                    "--listFields", "json", "--quantize", "--meshopt", "--jobs", "2", "--reproducible"],
                    capture_output=True, text=True)
                self.assertEqual(run.returncode, 0, run.stdout+run.stderr)
                expected = {"7": dict(mode=0, properties=dict(properties, _source_id="7", _source_layer=layer), parts=[(position,)])}
                for archive in (output, cli):
                    actual, report = decode(archive)
                    check_source(actual, expected, report["oraclePositionToleranceMetres"])
                cli_report = decode(cli)[1]
                for key in ("budgets", "metadata", "lodLevels", "lodToleranceMetres", "features", "skipInvalidEnabled", "repairEnabled"):
                    self.assertEqual(result.report[key], cli_report[key])
                self.assertEqual(result.report["layers"][0]["heightOffset"], 7)
                self.assertEqual(result.report["layers"][0]["heightMode"], cli_report["layers"][0]["heightMode"])
                if path.suffix == ".geojson":
                    doc = json.loads(path.read_text(encoding="utf-8"))
                    doc['features'].append(dict(type='Feature',id=8,properties=dict(name='invalid'),
                        geometry=dict(type='LineString',coordinates=[[9,1,17]])))
                    path.write_text(json.dumps(doc))
                else:
                    with closing(sqlite3.connect(path)) as db, db:
                        db.execute("INSERT INTO survey VALUES(8,?,'invalid')",
                            (b"GP\x00\x01"+struct.pack("<iBII3d",4326,1,1002,1,0,0,123),))
                strict_api = self.root / (path.suffix[1:]+"-strict-api.3tz")
                with self.assertRaises(rusty_tiles.DataError):
                    rusty_tiles.vector_to_3tz(path,strict_api,**options)
                self.assertFalse(strict_api.exists())
                strict_cli = self.root / (path.suffix[1:]+"-strict-cli.3tz")
                command = [os.environ["RUSTY_TILES_BIN"], "--json", "vector", "-i", str(path),
                    "-o", str(strict_cli), "--sourceCrs", "EPSG:4326", "--heightOffset", "7",
                    "--listFields", "json", "--quantize", "--meshopt", "--jobs", "2", "--reproducible"]
                refused = subprocess.run(command,capture_output=True,text=True)
                self.assertEqual(refused.returncode,3,refused.stdout+refused.stderr)
                self.assertEqual(json.loads(refused.stdout)['error']['kind'],'invalid_input')
                self.assertFalse(strict_cli.exists())
                skipped_api = self.root / (path.suffix[1:]+"-skip-api.3tz")
                skipped = rusty_tiles.vector_to_3tz(path,skipped_api,skip_invalid=True,**options)
                command.append('--skipInvalid')
                accepted = subprocess.run(command,capture_output=True,text=True)
                self.assertEqual(accepted.returncode,0,accepted.stdout+accepted.stderr)
                for archive in (skipped_api,strict_cli):
                    survivors, skip_report = decode(archive)
                    check_source(survivors,expected,skip_report['oraclePositionToleranceMetres'])
                    self.assertEqual(skip_report['features'],1)
                    self.assertEqual(skip_report['skippedFeatures'],1)
                self.assertTrue(skipped.report['skipInvalidEnabled'])


    def test_vector_unsupported_crs_and_height_refusals(self):
        source = self.root / "points.geojson"
        source.write_text(json.dumps({"type": "FeatureCollection", "features": [
            {"type": "Feature", "properties": {},
             "geometry": {"type": "Point", "coordinates": [0, 0, 0]}}
        ]}))
        output = self.root / "rejected.3tz"
        with self.assertRaisesRegex(rusty_tiles.UnsupportedError, "native-geospatial"):
            rusty_tiles.vector_to_3tz(source, output, source_crs="EPSG:26910", height_offset=0)
        self.assertFalse(output.exists())
        with self.assertRaises(rusty_tiles.DataError):
            rusty_tiles.vector_to_3tz(source, output, source_crs="local", height_offset=7)
        self.assertFalse(output.exists())

    def test_readme_example_in_clean_environment(self):
        self.assertEqual(os.environ["PATH"], "")
        installed_root = Path(os.environ["RUSTY_TILES_ACCEPTANCE_PACKAGE_ROOT"]).resolve()
        self.assertTrue(Path(rusty_tiles.__file__).resolve().is_relative_to(installed_root))
        self.assertEqual(rusty_tiles.__version__, importlib.metadata.version("rusty-tiles"))
        self.assertFalse(importlib.metadata.requires("rusty-tiles"))
        readme = (ROOT / "bindings/python/README.md").read_text(encoding="utf-8")
        example = readme.split("```python\n", 1)[1].split("```", 1)[0]
        write_local_mesh(self.root / "example.glb")
        previous = Path.cwd()
        try:
            os.chdir(self.root)
            exec(example, {})
        finally:
            os.chdir(previous)
        with zipfile.ZipFile(self.root / "example.3tz") as archive:
            self.assertIn("tileset.json", archive.namelist())

    def test_pack_and_convert(self):
        source = self.root / "model.glb"
        write_local_mesh(source)
        result = rusty_tiles.glb_to_3tz(
            str(source), self.root / "wrapped.3tz", anchor=(153.02, -27.47, 0),
            orientation_xyzw=(0, 0, 0, 1),
        )
        self.assertIsInstance(result, rusty_tiles.ModelWrapResult)
        self.assertEqual(result.report["profile"], "w1-static-model-v1")
        with zipfile.ZipFile(result.output) as archive:
            self.assertEqual(archive.read("model/source.glb"), source.read_bytes())
            self.assertEqual(json.loads(archive.read("conversion.json")), result.report)
        check = rusty_tiles.validate(result.output)
        self.assertEqual(check["contentReferences"], 1)
        extracted = self.root / "extracted"
        with zipfile.ZipFile(result.output) as archive:
            archive.extractall(extracted)
        # Generated index entries are not ordinary source members. Repacking
        # explicitly selects the extracted resources rather than a stale index.
        (extracted / "@3dtilesIndex1@").unlink()
        repacked = rusty_tiles.convert_to_3tz(extracted / "tileset.json", self.root / "repacked.3tz")
        self.assertTrue(rusty_tiles.validate(repacked.output)["ok"])
        self.assertIsInstance(repacked, rusty_tiles.PackageResult)
        self.assertTrue(repacked.archive)

    def test_model_products_capture_publication_and_reference_authority(self):
        source = self.root / "model space.glb"
        write_local_mesh(source)
        original = source.read_bytes()
        manifest = rusty_tiles.model_to_manifest(source)
        self.assertIsInstance(manifest, rusty_tiles.ModelManifestResult)
        self.assertEqual(manifest.output.name, "tileset.json")
        self.assertTrue(manifest.output.parent.samefile(source.parent))
        self.assertTrue(manifest.output.samefile(self.root / "tileset.json"))
        document = json.loads(manifest.output.read_bytes())
        self.assertEqual(document["root"]["content"]["uri"], "model%20space.glb")
        self.assertEqual(document["root"]["geometricError"], 0)
        self.assertGreaterEqual(document["geometricError"], 1)
        self.assertEqual(document["root"]["refine"], "REPLACE")
        self.assertEqual(manifest.report["root_geometric_error_metres"], 0)
        self.assertEqual(manifest.report["tileset_geometric_error_metres"], document["geometricError"])
        self.assertEqual(source.read_bytes(), original)
        before = manifest.output.read_bytes()
        error = RuntimeError("stop before model publication")

        def fail(event):
            if event.get("phase") == "ready_to_publish":
                raise error

        with self.assertRaises(RuntimeError) as caught:
            rusty_tiles.model_to_manifest(source, force=True, callback=fail)
        self.assertIs(caught.exception, error)
        self.assertEqual(manifest.output.read_bytes(), before)
        archive = self.root / "captured.3tz"

        def remove_captured(event):
            if event.get("phase") == "model_capture":
                source.unlink()

        result = rusty_tiles.glb_to_3tz(source, archive, callback=remove_captured)
        with zipfile.ZipFile(result.output) as package:
            self.assertEqual(package.read("model/source.glb"), original)
        self.assertFalse(source.exists())
        self.assertFalse(any(path.name.startswith((".model-work-", ".mesh-work-", ".rusty-tiles-"))
                             for path in self.root.iterdir()))

    def test_wrapper_domain_reductions_and_pure_placement_refusals(self):
        output = self.root / "absent" / "out.3tz"
        with self.assertRaises(rusty_tiles.UnsupportedError):
            rusty_tiles.glb_to_3tz(EXAMPLE, output)
        self.assertFalse(output.parent.exists())
        with self.assertRaises(rusty_tiles.InvalidRequestError):
            rusty_tiles.glb_to_3tz(self.root / "missing.glb", output,
                                  orientation_xyzw=(0, 0, 0, 1))
        self.assertFalse(output.parent.exists())
        with self.assertRaises(TypeError):
            rusty_tiles.glb_to_3tz(EXAMPLE, output, cartographic=(0, 0, 0))

    def package_source(self, name="source"):
        source = self.root / name
        source.mkdir()
        members = {
            "tileset.json": b'{"asset":{"version":"1.1"},"root":{}}\n',
            "opaque.bin": bytes(range(256)),
            "conversion.json": b'  {"producer":"source","custom":17}\n',
        }
        for member, payload in members.items():
            (source / member).write_bytes(payload)
        return source, members

    def test_package_receipt_members_and_precommit_events(self):
        source, members = self.package_source()
        output = self.root / "package.3tz"
        events = []

        def observe(event):
            self.assertFalse(output.exists(), "pack callback ran after installation")
            events.append(event)

        result = rusty_tiles.convert_to_3tz(source, output, callback=observe)
        self.assertIsInstance(result, rusty_tiles.PackageResult)
        self.assertTrue(result.archive)
        self.assertTrue(result.output.is_absolute())
        self.assertTrue(result.output.samefile(output))
        self.assertIsInstance(result.receipt, rusty_tiles.PackageReceipt)
        self.assertEqual(result.receipt.member_count, len(members))
        self.assertEqual(result.receipt.source_bytes, sum(map(len, members.values())))
        self.assertEqual(result.receipt.archive_bytes, output.stat().st_size)
        self.assertEqual(result.cleanup_diagnostics, [])
        self.assertGreaterEqual(len(events), 2)
        with zipfile.ZipFile(output) as archive:
            self.assertEqual(set(archive.namelist()), {*members, "@3dtilesIndex1@"})
            for member, payload in members.items():
                self.assertEqual(archive.read(member), payload)
        self.assert_package_index(output, members)

    def assert_package_index(self, output, members):
        """Independent stdlib reader: 24-byte MD5/uint64 records and ZIP offsets."""
        data = output.read_bytes()
        with zipfile.ZipFile(output) as archive:
            infos = archive.infolist()
            self.assertEqual(infos[0].filename, "tileset.json")
            self.assertEqual(infos[-1].filename, "@3dtilesIndex1@")
            self.assertTrue(all(info.compress_type == zipfile.ZIP_STORED for info in infos))
            index = archive.read("@3dtilesIndex1@")
            self.assertEqual(len(index), 24 * len(members))
            expected = {hashlib.md5(info.filename.encode("utf-8")).digest(): info
                        for info in infos[:-1]}
            self.assertEqual(len(expected), len(members))
            previous = None
            for low, high, offset in struct.iter_unpack("<QQQ", index):
                key = (low, high)
                if previous is not None:
                    self.assertGreater(key, previous, "index hashes are not strictly ordered")
                previous = key
                digest = struct.pack("<QQ", low, high)
                self.assertIn(digest, expected, "index hash does not identify a selected member")
                info = expected.pop(digest)
                self.assertEqual(offset, info.header_offset, "index offset differs from ZIP directory")
                self.assertEqual(data[offset:offset + 4], b"PK\x03\x04")
                name_length, extra_length = struct.unpack_from("<HH", data, offset + 26)
                name = data[offset + 30:offset + 30 + name_length]
                self.assertEqual(name.decode("utf-8"), info.filename)
                self.assertEqual(hashlib.md5(name).digest(), digest)
                payload_offset = offset + 30 + name_length + extra_length
                self.assertEqual(data[payload_offset:payload_offset + info.file_size], members[info.filename])
            self.assertEqual(expected, {})

    def test_package_independent_index_reader_detects_corrupt_hash_order_and_offset(self):
        source, members = self.package_source()
        output = self.root / "control-index.3tz"
        rusty_tiles.convert_to_3tz(source, output)
        self.assert_package_index(output, members)
        with zipfile.ZipFile(output) as archive:
            order = [info.filename for info in archive.infolist()[:-1]]
        for name, expected_error in [
            ("hash", "index hash does not identify"),
            ("order", "index hashes are not strictly ordered"),
            ("offset", "index offset differs"),
        ]:
            with self.subTest(corruption=name):
                candidate = self.root / f"bad-index-{name}.3tz"
                with zipfile.ZipFile(candidate, "w", compression=zipfile.ZIP_STORED) as archive:
                    for member in order:
                        archive.writestr(member, members[member])
                    # Correct offsets for this independently written ZIP keep
                    # each negative control isolated to its designated property.
                    records = sorted((*struct.unpack("<QQ", hashlib.md5(info.filename.encode()).digest()), info.header_offset)
                                     for info in archive.infolist())
                    index = b"".join(struct.pack("<QQQ", *record) for record in records)
                    if name == "hash":
                        index = b"\0" * 16 + index[16:]
                    elif name == "order":
                        index = index[24:48] + index[:24] + index[48:]
                    else:
                        index = index[:16] + struct.pack("<Q", 1) + index[24:]
                    archive.writestr("@3dtilesIndex1@", index)
                with self.assertRaisesRegex(AssertionError, expected_error):
                    self.assert_package_index(candidate, members)

    def test_package_early_and_final_callback_errors_preserve_exception_and_output(self):
        source, _ = self.package_source()
        observed = []
        rusty_tiles.convert_to_3tz(source, self.root / "control.3tz", callback=observed.append)
        self.assertGreaterEqual(len(observed), 2)
        for point in ("early", "final"):
            for force in (False, True):
                with self.subTest(point=point, force=force):
                    output = self.root / f"{point}-{force}.3tz"
                    original = b"previous destination bytes"
                    if force:
                        output.write_bytes(original)
                    failure = RuntimeError(f"pack observer failed at {point}")
                    calls = []

                    def fail(event):
                        if force:
                            self.assertEqual(output.read_bytes(), original)
                        else:
                            self.assertFalse(output.exists())
                        calls.append(event)
                        if point == "early" or event == observed[-1]:
                            raise failure

                    before = set(self.root.iterdir())
                    with self.assertRaises(RuntimeError) as caught:
                        rusty_tiles.convert_to_3tz(source, output, force=force, callback=fail)
                    self.assertIs(caught.exception, failure)
                    self.assertEqual(set(self.root.iterdir()), before)
                    self.assertEqual(len(calls), 1 if point == "early" else len(observed))
                    if force:
                        self.assertEqual(output.read_bytes(), original)
                    else:
                        self.assertFalse(output.exists())

    def test_package_nested_repeated_and_concurrent_calls_are_independent(self):
        source, members = self.package_source()
        nested = []
        outer_events = []
        outer_output = self.root / "outer.3tz"

        def observe(event):
            self.assertFalse(outer_output.exists())
            outer_events.append(event)
            if not nested:
                nested.append(rusty_tiles.convert_to_3tz(source, self.root / "nested.3tz"))

        outer = rusty_tiles.convert_to_3tz(source, outer_output, callback=observe)
        self.assertEqual(len(nested), 1)
        self.assertTrue(outer_events)
        failure = RuntimeError("independent failed invocation")

        def fail(event):
            raise failure

        with self.assertRaises(RuntimeError) as caught:
            rusty_tiles.convert_to_3tz(source, self.root / "failed.3tz", callback=fail)
        self.assertIs(caught.exception, failure)

        def convert(index):
            events = []
            output = self.root / f"parallel-package-{index}.3tz"

            def callback(event):
                self.assertFalse(output.exists())
                events.append(event)

            result = rusty_tiles.convert_to_3tz(source, output, callback=callback)
            return result, events

        with ThreadPoolExecutor(max_workers=2) as pool:
            concurrent = list(pool.map(convert, range(4)))
        self.assertEqual(len({result.output for result, _ in concurrent}), 4)
        for result in [outer, *nested, *(result for result, _ in concurrent)]:
            self.assertEqual(result.receipt.member_count, len(members))
            with zipfile.ZipFile(result.output) as archive:
                self.assertEqual(archive.read("conversion.json"), members["conversion.json"])
        for _, events in concurrent:
            self.assertEqual(events, outer_events)

    def test_package_invalid_requests_source_errors_and_output_conflicts(self):
        source, _ = self.package_source()
        output = self.root / "output.3tz"
        with self.assertRaises(TypeError):
            rusty_tiles.convert_to_3tz(source, output, callback=42)
        self.assertFalse(output.exists())
        with self.assertRaises(rusty_tiles.TilesIOError) as caught:
            rusty_tiles.convert_to_3tz(self.root / "missing", self.root / "not-created" / "output.3tz")
        self.assertEqual(caught.exception.kind, "io")
        self.assertFalse((self.root / "not-created").exists())
        (source / "@3dtilesIndex1@").write_bytes(b"stale generated index")
        with self.assertRaises(rusty_tiles.InvalidRequestError) as caught:
            rusty_tiles.convert_to_3tz(source, self.root / "not-created" / "output.3tz")
        self.assertEqual(caught.exception.kind, "invalid_request")
        self.assertFalse((self.root / "not-created").exists())
        (source / "@3dtilesIndex1@").unlink()
        rusty_tiles.convert_to_3tz(source, output)
        before = output.read_bytes()
        with self.assertRaises(rusty_tiles.OutputExistsError) as caught:
            rusty_tiles.convert_to_3tz(source, output)
        self.assertEqual(caught.exception.kind, "output_conflict")
        self.assertEqual(output.read_bytes(), before)
        with self.assertRaises(rusty_tiles.InvalidRequestError):
            rusty_tiles.convert_to_3tz(source, source / "overlap.3tz", force=True)
        self.assertFalse((source / "overlap.3tz").exists())
        with self.assertRaises(rusty_tiles.InvalidRequestError):
            rusty_tiles.convert_to_3tz(source, self.root / "bad-extension.zip")
        self.assertFalse((self.root / "bad-extension.zip").exists())

    def test_local_points_progress_and_force(self):
        source = self.root / "points.las"
        write_las(source)
        events = []
        output = self.root / "points.3tz"
        result = rusty_tiles.point_cloud_to_3tz(
            source, output, max_points=2, chunk_points=1, callback=events.append,
         source_crs="local",)
        self.assertEqual(result.report["points"], 4)
        self.assertEqual((result.report["metadata"], result.report["properties"]), (False, []))
        self.assertTrue(rusty_tiles.validate(output)["ok"])
        phases = {e["phase"] for e in events if e["event"] == "progress"}
        self.assertTrue({"ingestion", "tiling"}.issubset(phases))
        before = output.read_bytes()
        with self.assertRaises(rusty_tiles.OutputExistsError):
            rusty_tiles.point_cloud_to_3tz(source, output, source_crs="local")
        self.assertEqual(output.read_bytes(), before)
        rusty_tiles.point_cloud_to_3tz(source, output, force=True, source_crs="local")
        self.assertTrue(rusty_tiles.validate(output)["ok"])

    def test_point_coordinates_are_required_before_callbacks(self):
        source = self.root / "coordinates.las"
        write_las(source)
        output = self.root / "coordinates.3tz"
        events = []
        with self.assertRaises(TypeError):
            rusty_tiles.point_cloud_to_3tz(source, output, callback=events.append)
        with self.assertRaises(rusty_tiles.InvalidRequestError):
            rusty_tiles.point_cloud_to_3tz(source, output, source_crs="local",
                                         height_offset=0, callback=events.append)
        self.assertEqual(events, [])
        self.assertFalse(output.exists())

    def test_retired_explicit_keyword_is_an_unknown_argument(self):
        # Explicit vector and point-cloud output retired in 0.4.0 (H6); the
        # keyword is rejected before any input or output work.
        source = self.root / "retired.las"
        write_las(source)
        output = self.root / "retired.3tz"
        events = []
        for value in (True, False):
            with self.assertRaisesRegex(TypeError, "explicit"):
                rusty_tiles.point_cloud_to_3tz(source, output, source_crs="local",
                                             explicit=value, callback=events.append)
            with self.assertRaisesRegex(TypeError, "explicit"):
                rusty_tiles.vector_to_3tz(self.root / "absent.geojson", output,
                                          source_crs="local", explicit=value,
                                          callback=events.append)
        self.assertEqual(events, [])
        self.assertFalse(output.exists())

    def test_point_callback_abort_preserves_output_and_reentry_is_isolated(self):
        source = self.root / "callback-points.las"
        write_las(source)
        output = self.root / "callback-points.3tz"
        rusty_tiles.point_cloud_to_3tz(source, output, source_crs="local")
        original = output.read_bytes()
        for exception in (RuntimeError("point observer failed"), KeyboardInterrupt()):
            def fail(event):
                raise exception
            with self.assertRaises(type(exception)) as caught:
                rusty_tiles.point_cloud_to_3tz(source, output, source_crs="local",
                                             force=True, callback=fail)
            self.assertIs(caught.exception, exception)
            self.assertEqual(output.read_bytes(), original)
        nested = self.root / "nested-points.3tz"
        nested_results = []
        def reenter(event):
            if not nested_results:
                nested_results.append(None)
                nested_results[0] = rusty_tiles.point_cloud_to_3tz(
                    source, nested, source_crs="local", max_points=1)
        result = rusty_tiles.point_cloud_to_3tz(source, output, source_crs="local",
                                               force=True, callback=reenter, max_points=2)
        self.assertEqual(result.report["points"], 4)
        self.assertEqual(nested_results[0].report["points"], 4)
        self.assertTrue(rusty_tiles.validate(output)["ok"])
        self.assertTrue(rusty_tiles.validate(nested)["ok"])
        self.assertEqual(result.cleanup_diagnostics, [])

    def test_georeferenced_points_and_unsupported_datum(self):
        source = self.root / "points.las"
        write_las(source)
        output = self.root / "globe.3tz"
        result = rusty_tiles.point_cloud_to_3tz(
            source, output, source_crs="EPSG:4326", height_offset=7,
        )
        self.assertEqual(result.report["resolvedCrs"], "EPSG:4326")
        self.assertTrue(rusty_tiles.validate(output)["ok"])
        with zipfile.ZipFile(output) as archive:
            tileset = json.loads(archive.read("tileset.json"))
        # Independently calculate the ECEF bounding-box centre used by the root.
        positions = []
        a = 6378137.0
        e2 = 1 - (1 - 1 / 298.257223563) ** 2
        for lon, lat, height in [(0, 0, 7), (1, 0, 7), (0, 1, 7), (1, 1, 8)]:
            lon, lat = math.radians(lon), math.radians(lat)
            n = a / math.sqrt(1 - e2 * math.sin(lat) ** 2)
            positions.append(((n + height) * math.cos(lat) * math.cos(lon),
                              (n + height) * math.cos(lat) * math.sin(lon),
                              (n * (1 - e2) + height) * math.sin(lat)))
        expected = [(min(p[i] for p in positions) + max(p[i] for p in positions)) / 2
                    for i in range(3)]
        for actual, expected in zip(tileset["root"]["transform"][12:15], expected):
            self.assertAlmostEqual(actual, expected, delta=0.001)
        rejected = self.root / "rejected.3tz"
        with self.assertRaisesRegex(rusty_tiles.UnsupportedError, "native-geospatial"):
            rusty_tiles.point_cloud_to_3tz(
                source, rejected, source_crs="EPSG:26910", height_offset=0,
            )
        self.assertFalse(rejected.exists())

    def test_resolve_source_crs_matches_the_converters(self):
        keys = {"accepted", "kind", "definition", "crsOperation", "summary", "refusal"}
        for code, operation_id in (("EPSG:7856", "EPSG:8450"), ("EPSG:28356", "EPSG:1150")):
            with self.subTest(code=code):
                check = rusty_tiles.resolve_source_crs(code)
                self.assertEqual(set(check), keys)
                self.assertTrue(check["accepted"])
                self.assertEqual(check["kind"], "allowlist")
                self.assertIn("+zone=56 +south", check["definition"])
                self.assertIsNone(check["refusal"])
                operation = check["crsOperation"]
                self.assertEqual((operation["source"], operation["kind"]), (code, "null"))
                self.assertEqual(operation["operationId"], operation_id)
                self.assertEqual(operation["accuracyMetres"], 3.0)
                self.assertIn("EPSG v13", operation["verification"])
                self.assertTrue(check["summary"].endswith("EPSG-stated accuracy 3 m"))
        # The same operation a conversion reports (geographic GDA2020 suits the LAS degrees).
        source = self.root / "gda.las"
        write_las(source)
        result = rusty_tiles.point_cloud_to_3tz(
            source, self.root / "gda.3tz", source_crs="EPSG:7844", height_offset=0,
        )
        self.assertEqual(result.report["crsOperation"],
                         rusty_tiles.resolve_source_crs("EPSG:7844")["crsOperation"])

        utm = rusty_tiles.resolve_source_crs(" EPSG:32756 ")
        self.assertEqual((utm["accepted"], utm["kind"], utm["crsOperation"]), (True, "builtin", None))
        self.assertEqual(utm["definition"], "+proj=utm +zone=56 +south +datum=WGS84 +units=m")
        self.assertEqual(utm["summary"], "EPSG:32756: WGS 84, no datum change")

        helmert = "+proj=longlat +ellps=intl +towgs84=-87,-98,-121,0,0,0,0 +no_defs"
        proj = rusty_tiles.resolve_source_crs(helmert)
        self.assertEqual((proj["accepted"], proj["kind"], proj["definition"]), (True, "proj", helmert))
        self.assertIsNone(proj["crsOperation"])

        # A refusal is returned with the converters' own message.
        refused = rusty_tiles.resolve_source_crs("EPSG:27700")
        self.assertEqual((refused["accepted"], refused["kind"]), (False, "allowlist"))
        self.assertIsNone(refused["definition"])
        self.assertIsNone(refused["crsOperation"])
        self.assertIn("EPSG:27700 is not in the standard build's GDAL-verified EPSG allow-list",
                      refused["refusal"])
        with self.assertRaises(rusty_tiles.UnsupportedError) as caught:
            rusty_tiles.point_cloud_to_3tz(
                source, self.root / "bng.3tz", source_crs="EPSG:27700", height_offset=0,
            )
        self.assertIn(refused["refusal"], str(caught.exception))
        self.assertIsNone(rusty_tiles.resolve_source_crs("not a crs")["kind"])

        for bad in (None, 7856, b"EPSG:7856"):
            with self.subTest(bad=bad), self.assertRaises(TypeError):
                rusty_tiles.resolve_source_crs(bad)
        for empty in ("", "   "):
            with self.subTest(empty=empty), self.assertRaises(rusty_tiles.InvalidRequestError):
                rusty_tiles.resolve_source_crs(empty)

    def test_supported_epsg_codes_all_resolve(self):
        codes = rusty_tiles.supported_epsg_codes()
        numbers = [int(code.removeprefix("EPSG:")) for code in codes]
        self.assertEqual(codes, [f"EPSG:{number}" for number in numbers])
        self.assertEqual(numbers, sorted(set(numbers)))
        info = rusty_tiles.crs_table_info()
        self.assertEqual(set(info), {"epsg", "proj", "gdal", "codes", "builtin", "allowList"})
        self.assertEqual(info["codes"], len(codes))
        self.assertEqual(info["builtin"] + info["allowList"], len(codes))
        self.assertEqual(info["builtin"], 123)
        self.assertTrue(info["epsg"].startswith("v") and info["proj"] and info["gdal"])
        for code in ("EPSG:4326", "EPSG:3857", "EPSG:32601", "EPSG:32760", "EPSG:7856", "EPSG:28356"):
            self.assertIn(code, codes)
        self.assertNotIn("EPSG:27700", codes)
        kinds = {"builtin": 0, "allowlist": 0}
        for code in codes:
            check = rusty_tiles.resolve_source_crs(code)
            self.assertTrue(check["accepted"], (code, check["refusal"]))
            kinds[check["kind"]] += 1
        self.assertEqual(kinds, {"builtin": info["builtin"], "allowlist": info["allowList"]})

    def test_las_header_crs_matches_explicit_crs(self):
        source = self.root / "header.las"
        write_las(source, epsg=4326)
        documents = []
        for crs in ("header", "EPSG:4326"):
            output = self.root / f"{crs.replace(':', '-')}.3tz"
            result = rusty_tiles.point_cloud_to_3tz(
                source, output, source_crs=crs, height_offset=7,
            )
            self.assertEqual(result.report["resolvedCrs"], "EPSG:4326")
            self.assertEqual(result.report["heightOffset"], 7)
            self.assertTrue(rusty_tiles.validate(output)["ok"])
            with zipfile.ZipFile(output) as archive:
                documents.append(json.loads(archive.read("tileset.json")))
        self.assertEqual(documents[0], documents[1])

    def test_georeferenced_points_require_height_decision(self):
        source = self.root / "points.las"
        write_las(source)
        output = self.root / "rejected.3tz"
        for height in (None, float("nan"), float("inf")):
            with self.subTest(height=height):
                with self.assertRaisesRegex(rusty_tiles.InvalidRequestError, "heightOffset"):
                    rusty_tiles.point_cloud_to_3tz(
                        source, output, source_crs="EPSG:4326", height_offset=height,
                    )
                self.assertFalse(output.exists())
        with self.assertRaisesRegex(rusty_tiles.DataError, "no CRS"):
            rusty_tiles.point_cloud_to_3tz(source, output, source_crs="header", height_offset=0)
        self.assertFalse(output.exists())

    def test_point_metadata_attributes_are_available_from_python(self):
        source = self.root / "points.las"
        write_las(source)
        output = self.root / "attributes.3tz"
        rusty_tiles.point_cloud_to_3tz(source, output, max_points=2, metadata=True,
                                     metadata_attributes=True, source_crs="local")
        self.assertTrue(rusty_tiles.validate(output)["ok"])
        with zipfile.ZipFile(output) as archive:
            for entry in archive.namelist():
                if not entry.endswith(".glb"):
                    continue
                payload = archive.read(entry)
                length = struct.unpack_from("<I", payload, 12)[0]
                gltf = json.loads(payload[20:20 + length])
                binary = payload[28 + length:]
                metadata = gltf["extensions"]["EXT_structural_metadata"]
                primitive = gltf["meshes"][0]["primitives"][0]
                self.assertEqual(primitive["extensions"]["EXT_structural_metadata"]["propertyAttributes"], [0])
                for name, expected, kind in (("classification", 2, "B"),
                                             ("intensity", 7, "H"),
                                             ("return_number", 1, "B")):
                    self.assertIn(name, metadata["propertyTables"][0]["properties"])
                    prop = metadata["propertyAttributes"][0]["properties"][f"vertex_{name}"]
                    accessor = gltf["accessors"][primitive["attributes"][prop["attribute"]]]
                    view = gltf["bufferViews"][accessor["bufferView"]]
                    for index in range(accessor["count"]):
                        at = view.get("byteOffset", 0) + index * view["byteStride"]
                        self.assertEqual(struct.unpack_from("<" + kind, binary, at)[0], expected)

    def test_typed_errors_and_failed_publication(self):
        for error in (rusty_tiles.DataError, rusty_tiles.EnvironmentError,
                      rusty_tiles.OutputExistsError, rusty_tiles.TilesIOError, rusty_tiles.UnsupportedError):
            self.assertTrue(issubclass(error, rusty_tiles.TilesError))
        output = self.root / "missing.3tz"
        with self.assertRaises(rusty_tiles.TilesIOError):
            rusty_tiles.point_cloud_to_3tz(self.root / "missing.las", output, source_crs="local")
        self.assertFalse(output.exists())
        bad = self.root / "bad.3tz"
        bad.write_bytes(b"invalid ZIP")
        with self.assertRaises(rusty_tiles.DataError):
            rusty_tiles.validate(bad)
        empty_package = self.root / "empty-package"
        empty_package.mkdir()
        with self.assertRaises(rusty_tiles.DataError):
            rusty_tiles.convert_to_3tz(empty_package, output)
        for removed in ("mesh_to_3tz", "mesh_local_to_3tz", "MeshResult", "ConversionResult"):
            self.assertFalse(hasattr(rusty_tiles, removed), removed)
        self.assertFalse(output.exists())

    def test_validate_reports_coarse_normal_inversion_as_a_warning(self):
        # Coarse tiles from before #336 shade some faces against their winding: still ok,
        # with the named warning and its per-depth census.
        report = rusty_tiles.validate(ROOT / "tests/fixtures/coarse_normals/prefix.3tz",
                                      expect_profile="hlod")
        self.assertIs(report["ok"], True)
        self.assertEqual([w["code"] for w in report["warnings"]], ["coarseNormalInversion"])
        self.assertIn("340 of 6143 faces", report["warnings"][0]["message"])
        census = report["interfaceCensus"]["coarseNormals"]
        self.assertEqual(
            {key: census[key] for key in ("boundDegrees", "tiles", "faces", "skippedTiles",
                                          "invertedTiles", "invertedFaces",
                                          "invertedTilesByDepth", "invertedFacesByDepth")},
            {"boundDegrees": 90, "tiles": 1, "faces": 6143, "skippedTiles": 0,
             "invertedTiles": 1, "invertedFaces": 340,
             "invertedTilesByDepth": [1], "invertedFacesByDepth": [340]})
        self.assertNotIn("coarseNormalInversion", report["checks"])

    def test_validate_reports_decoded_content_containment(self):
        def package(name, half, position, node):
            data = self.root / name
            data.mkdir()
            payload = struct.pack("<3f", *position)
            bound = list(struct.unpack("<3f", payload))
            document = json.dumps({
                "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}],
                "nodes": [node], "buffers": [{"byteLength": 12}],
                "bufferViews": [{"buffer": 0, "byteLength": 12}],
                "accessors": [{"bufferView": 0, "componentType": 5126, "type": "VEC3",
                               "count": 1, "min": bound, "max": bound}],
                "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "mode": 0}]}],
            }).encode()
            document += b" " * (-len(document) % 4)
            glb = (struct.pack("<4sII", b"glTF", 2, 28 + len(document) + 12)
                   + struct.pack("<I4s", len(document), b"JSON") + document
                   + struct.pack("<I4s", 12, b"BIN\0") + payload)
            (data / "a.glb").write_bytes(glb)
            (data / "tileset.json").write_text(json.dumps({
                "asset": {"version": "1.1"}, "geometricError": 0,
                "root": {"boundingVolume": {"box": [0, 0, 0, half[0], 0, 0, 0, half[1], 0, 0, 0, half[2]]},
                         "geometricError": 0, "content": {"uri": "a.glb"}},
            }))
            return rusty_tiles.convert_to_3tz(data, self.root / f"{name}.3tz").output

        # glTF (1, 2, 3) is (1, -3, 2) in the z-up tile frame: on the box faces.
        report = rusty_tiles.validate(package("inside", (1, 3, 2), (1, 2, 3), {"mesh": 0}))
        self.assertIn("decodedContentContainment", report["checks"])
        self.assertNotIn("decodedContentBounds", report["notInspected"])
        self.assertNotIn("scene transforms", report["notInspected"])
        self.assertIn("skins, animations, morph targets and rendered extent", report["notInspected"])
        # VS-A: payload rows are a list by default, so the report is plain JSON data; with
        # lazy_payloads=True they are a read-only sequence read on demand. The report keeps
        # the CLI's sorted key order and states no scratch when nothing spilled.
        self.assertEqual(list(report), sorted(report))
        self.assertNotIn("scratch", report)
        self.assertIsInstance(report["payloads"], list)
        self.assertEqual(json.loads(json.dumps(report)), report)
        [row] = report["payloads"]
        self.assertEqual(row["uri"], "a.glb")
        self.assertEqual(sorted(row), ["accessorsChecked", "primitivesChecked", "uri", "vertices"])
        lazy = rusty_tiles.validate(package("inside-lazy", (1, 3, 2), (1, 2, 3), {"mesh": 0}),
                                    lazy_payloads=True)
        rows = lazy["payloads"]
        self.assertEqual(type(rows).__name__, "ValidationPayloads")
        self.assertEqual(list(lazy), list(report))
        self.assertEqual(len(rows), 1)
        self.assertEqual((rows[0], rows[-1], rows[0:5], list(rows), list(rows)),
                         (row, row, [row], [row], [row]))
        for index in (1, -2):
            with self.assertRaises(IndexError):
                rows[index]
        with self.assertRaises(TypeError):
            json.dumps(lazy)
        self.assertEqual(json.loads(json.dumps({**lazy, "payloads": list(rows)}))["payloads"], [row])
        self.assertEqual(
            {key: report["limits"][key] for key in (
                "containmentSpanBits", "containmentWorkUnits", "containmentBytesRead",
                "containmentDecodedBytes", "containmentNodeDepth")},
            {"containmentSpanBits": 4096, "containmentWorkUnits": 2**29,
             "containmentBytesRead": 2**31, "containmentDecodedBytes": 2**31,
             "containmentNodeDepth": 64},
        )
        with self.assertRaises(rusty_tiles.DataError) as caught:
            rusty_tiles.validate(package("outside", (1, 3, 1.9999999999999998), (1, 2, 3), {"mesh": 0}))
        self.assertEqual(
            str(caught.exception),
            "decoded content outside bounding volume: content=a.glb depth=0 volume=own "
            "node=0 mesh=0 primitive=0 vertex=0",
        )
        report = rusty_tiles.validate(package("skinned", (1, 1, 1), (9, 9, 9), {"mesh": 0, "skin": 0}))
        self.assertNotIn("decodedContentContainment", report["checks"])
        self.assertIn("decodedContentBounds", report["notInspected"])
        self.assertIn("decodedContentBounds.skin", report["notInspected"])
        self.assertIn("scene transforms", report["notInspected"])

    def test_validate_hlod_expectation(self):
        # Review r12/r13: the HLOD expectation belongs to the caller or the archive's own
        # declaration, never to payload labels whose removal it must detect. A tileset whose
        # payloads carry no source identity passes as generic unless HLOD is expected.
        payload = struct.pack("<9f", 0, 0, 0, 1, 0, 0, 0, 1, 0)
        document = json.dumps({
            "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}],
            "nodes": [{"mesh": 0}], "buffers": [{"byteLength": 36}],
            "bufferViews": [{"buffer": 0, "byteLength": 36}],
            "accessors": [{"bufferView": 0, "componentType": 5126, "type": "VEC3",
                           "count": 3, "min": [0, 0, 0], "max": [1, 1, 0]}],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
        }).encode()
        document += b" " * (-len(document) % 4)
        glb = (struct.pack("<4sII", b"glTF", 2, 28 + len(document) + 36)
               + struct.pack("<I4s", len(document), b"JSON") + document
               + struct.pack("<I4s", 36, b"BIN\0") + payload)
        archives = {}
        for name in ("undeclared", "asset", "report"):
            data = self.root / f"stripped-{name}"
            data.mkdir()
            (data / "a.glb").write_bytes(glb)
            asset = {"version": "1.1"}
            if name == "asset":
                # An HLOD declaration also declares its texture rule (the fast form here).
                asset["extras"] = {"rustyTiles": {"lod": "hlod", "textureError": {
                    "version": 1, "pxPerTexel": None, "refinableRatio": 1.25}}}
            if name == "report":
                (data / "conversion.json").write_text(json.dumps({"lod": "hlod"}))
            (data / "tileset.json").write_text(json.dumps({
                "asset": asset, "geometricError": 0,
                "root": {"boundingVolume": {"box": [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]},
                         "geometricError": 0, "content": {"uri": "a.glb"}},
            }))
            archives[name] = rusty_tiles.convert_to_3tz(
                data, self.root / f"stripped-{name}.3tz").output
        for name, archive in archives.items():
            with self.assertRaisesRegex(rusty_tiles.TilesError, "hlodFeatureIds", msg=name):
                rusty_tiles.validate(archive, expect_profile="hlod")
            if name == "undeclared":
                report = rusty_tiles.validate(archive)
                self.assertNotIn("hlodFeatureIds", report["checks"])
            else:
                with self.assertRaisesRegex(rusty_tiles.TilesError, "hlodFeatureIds", msg=name):
                    rusty_tiles.validate(archive)
        missing = self.root / "absent.3tz"
        for bad in ("HLOD", "h17", ""):
            with self.assertRaises(ValueError, msg=bad):
                rusty_tiles.validate(missing, expect_profile=bad)
        with self.assertRaises(TypeError):
            rusty_tiles.validate(missing, expect_profile=1)

    def test_validate_limit_surface(self):
        # VS-C: opt-in caps are None, overrides are validated before any I/O, a limit refusal
        # carries its structured cause, and the callback sees progress and can stop the run.
        data = self.root / "limits"
        data.mkdir()
        payload = struct.pack("<3f", 0, 0, 0)
        document = json.dumps({
            "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}],
            "nodes": [{"mesh": 0}], "buffers": [{"byteLength": 12}],
            "bufferViews": [{"buffer": 0, "byteLength": 12}],
            "accessors": [{"bufferView": 0, "componentType": 5126, "type": "VEC3",
                           "count": 1, "min": [0, 0, 0], "max": [0, 0, 0]}],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "mode": 0}]}],
        }).encode()
        document += b" " * (-len(document) % 4)
        (data / "a.glb").write_bytes(
            struct.pack("<4sII", b"glTF", 2, 28 + len(document) + 12)
            + struct.pack("<I4s", len(document), b"JSON") + document
            + struct.pack("<I4s", 12, b"BIN\0") + payload)
        (data / "tileset.json").write_text(json.dumps({
            "asset": {"version": "1.1"}, "geometricError": 0,
            "root": {"boundingVolume": {"box": [0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]},
                     "geometricError": 0, "content": {"uri": "a.glb"}},
        }))
        archive = rusty_tiles.convert_to_3tz(data, self.root / "limits.3tz").output
        with zipfile.ZipFile(archive) as opened:
            stored = sum(info.compress_size for info in opened.infolist())
        report = rusty_tiles.validate(archive)
        self.assertEqual(report["storedBytes"], stored)
        for key in ("sourceArchiveBytes", "archiveEntries", "centralDirectoryBytes",
                    "archiveStoredBytes"):
            self.assertIsNone(report["limits"][key])
        self.assertEqual(report["limits"]["liveDocumentBytes"], 2**28)
        self.assertEqual(report["limitDerivation"]["model"], 1)
        self.assertEqual(report["limitDerivation"]["budgets"]["hierarchyVisits"],
                         {"floor": 2**18, "perStoredByte": [1, 8], "source": "floor"})
        capped = rusty_tiles.validate(archive, max_volume={"archiveStoredBytes": stored,
                                                           "references": 2**64 - 1})
        self.assertEqual(capped["limits"]["archiveStoredBytes"], stored)
        self.assertEqual(capped["limitDerivation"]["budgets"]["references"]["source"], "explicit")
        missing = self.root / "absent.3tz"
        for bad in ({"jsonBytes": 1}, {"unknown": 1}, {"references": True},
                    {"references": -1}, {"references": 2**64}, {"references": 1.0},
                    {"references": "1"}, {1: 1}, [("references", 1)]):
            with self.assertRaises(rusty_tiles.InvalidRequestError, msg=repr(bad)):
                rusty_tiles.validate(missing, max_volume=bad)
        with self.assertRaises(rusty_tiles.InvalidRequestError):
            rusty_tiles.validate(missing, scratch_dir=self.root / "no-such-dir")
        with self.assertRaises(rusty_tiles.ResourceLimitError) as caught:
            rusty_tiles.validate(archive, max_volume={"archiveStoredBytes": stored - 1})
        self.assertEqual(caught.exception.limit, {"limit": "archiveStoredBytes",
                                                  "value": stored - 1, "observed": stored,
                                                  "derivation": "cap"})
        self.assertTrue(str(caught.exception).endswith(
            f"(limit archiveStoredBytes={stored - 1}, cap)"))
        events = []
        rusty_tiles.validate(archive, callback=events.append)
        self.assertEqual([event["phase"] for event in events],
                         ["validate.hash", "validate.traverse", "validate.stream",
                          "validate.rows"])

        def interrupt(event):
            raise KeyboardInterrupt

        with self.assertRaises(KeyboardInterrupt):
            rusty_tiles.validate(archive, callback=interrupt)

        # #342: the memory budget and workers are reported and change nothing else.
        def verdict(report):
            return {k: v for k, v in report.items() if k not in ("resources", "scratch")}

        # A default run of a small archive that spilled nothing has no host-dependent members.
        self.assertNotIn("resources", report)
        self.assertNotIn("scratch", report)
        for budget, jobs in ((1 << 30, 1), (4 << 30, None), (512 << 20, 2)):
            other = rusty_tiles.validate(archive, memory_budget_bytes=budget, jobs=jobs)
            self.assertEqual(verdict(other), verdict(report))
            self.assertEqual(other["resources"]["memoryBudget"]["requestedBytes"], budget)
            self.assertEqual(other["resources"]["memoryBudget"]["source"], "explicit")
            self.assertEqual(other["resources"]["jobs"]["requested"],
                             "auto" if jobs is None else str(jobs))
        with self.assertRaises(rusty_tiles.ResourceLimitError):
            rusty_tiles.validate(archive, memory_budget_bytes=(512 << 20) - 1)
        for bad in (0, -1, 2**64):
            with self.assertRaises(rusty_tiles.InvalidRequestError, msg=repr(bad)):
                rusty_tiles.validate(missing, memory_budget_bytes=bad)
        for bad in (True, 1.0, "1GiB"):
            with self.assertRaises(TypeError, msg=repr(bad)):
                rusty_tiles.validate(missing, memory_budget_bytes=bad)
        with self.assertRaises(rusty_tiles.InvalidRequestError):
            rusty_tiles.validate(missing, jobs=0)
        with self.assertRaises(TypeError):
            rusty_tiles.validate(missing, jobs="auto")

    def test_validate_reads_implicit_roots_with_rust_parity(self):
        """I1 parity with tests/i1_implicit_read.rs: labels, counts and categories."""
        def point_glb():
            document = json.dumps({
                "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}],
                "nodes": [{"mesh": 0}], "buffers": [{"byteLength": 12}],
                "bufferViews": [{"buffer": 0, "byteLength": 12}],
                "accessors": [{"bufferView": 0, "componentType": 5126, "type": "VEC3",
                               "count": 1, "min": [0, 0, 0], "max": [0, 0, 0]}],
                "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "mode": 0}]}],
            }).encode()
            document += b" " * (-len(document) % 4)
            return (struct.pack("<4sII", b"glTF", 2, 28 + len(document) + 12)
                    + struct.pack("<I4s", len(document), b"JSON") + document
                    + struct.pack("<I4s", 12, b"BIN\0") + bytes(12))

        def package(name, template):
            # QUADTREE L = 2, A = 2: five constant-available tiles with content.
            data = self.root / name
            (data / "s/0/0").mkdir(parents=True)
            subtree = json.dumps({"tileAvailability": {"constant": 1},
                                  "contentAvailability": [{"constant": 1}],
                                  "childSubtreeAvailability": {"constant": 0}}).encode()
            subtree += b" " * (-len(subtree) % 8)
            (data / "s/0/0/0.subtree").write_bytes(
                b"subt" + struct.pack("<IQQ", 1, len(subtree), 0) + subtree)
            for level, x, y in ((0, 0, 0), (1, 0, 0), (1, 1, 0), (1, 0, 1), (1, 1, 1)):
                (data / f"c/{level}/{x}").mkdir(parents=True, exist_ok=True)
                (data / f"c/{level}/{x}/{y}.glb").write_bytes(point_glb())
            (data / "tileset.json").write_text(json.dumps({
                "asset": {"version": "1.1"}, "geometricError": 16,
                "root": {"boundingVolume": {"box": [0, 0, 0, 8, 0, 0, 0, 8, 0, 0, 0, 8]},
                         "geometricError": 16, "refine": "REPLACE", "content": {"uri": template},
                         "implicitTiling": {"subdivisionScheme": "QUADTREE", "subtreeLevels": 2,
                                            "availableLevels": 2,
                                            "subtrees": {"uri": "s/{level}/{x}/{y}.subtree"}}},
            }))
            return rusty_tiles.convert_to_3tz(data, self.root / f"{name}.3tz").output

        report = rusty_tiles.validate(package("implicit", "c/{level}/{x}/{y}.glb"))
        self.assertEqual((report["tiles"], report["contentReferences"]), (5, 5))
        checks = report["checks"]
        self.assertEqual(checks.index("implicitAddressingAndAvailability"),
                         checks.index("hierarchyBounds") + 1)
        for label in ("recordedBudgets.implicitTileExtras", "decodedContentBounds.derivedImplicitVolume"):
            self.assertIn(label, report["notInspected"])
        self.assertNotIn("implicitAddressingAndAvailability", report["notInspected"])
        # X-1: a JSON content template is Unsupported at root admission.
        with self.assertRaises(rusty_tiles.UnsupportedError) as caught:
            rusty_tiles.validate(package("json-template", "c/{level}/{x}/{y}.json"))
        self.assertEqual(str(caught.exception),
                         "implicit: unsupported external tileset content template in tileset.json")

class RecordingResult(unittest.TextTestResult):
    """Also records the tests that passed, so a runner can require a named one."""

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.passed = []

    def addSuccess(self, test):
        super().addSuccess(test)
        self.passed.append(test.id())


if __name__ == "__main__":
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(WheelAPI)
    result = unittest.TextTestRunner(verbosity=2, resultclass=RecordingResult).run(suite)
    evidence = {
        "python": sys.version,
        "platform": platform.platform(),
        "machine": platform.machine(),
        "package_version": rusty_tiles.__version__,
        "package_file": rusty_tiles.__file__,
        "wheel_sha256": os.environ.get("RUSTY_TILES_ACCEPTANCE_WHEEL_SHA256"),
        "empty_path": os.environ.get("PATH") == "",
        "tests_run": result.testsRun,
        "failures": len(result.failures),
        "errors": len(result.errors),
        "skipped": len(result.skipped),
        "skips": [f"{test.id()}: {reason}" for test, reason in result.skipped],
        "passed": result.passed,
        "ok": result.wasSuccessful(),
    }
    if "bpy" in sys.modules:
        import bpy
        evidence["blender"] = bpy.app.version_string
        evidence["blender_version"] = list(bpy.app.version)
        evidence["blender_build_hash"] = bpy.app.build_hash.decode("ascii")
    if report := os.environ.get("RUSTY_TILES_ACCEPTANCE_REPORT"):
        destination = Path(report)
        destination.parent.mkdir(parents=True, exist_ok=True)
        destination.write_text(json.dumps(evidence, indent=2) + "\n")
    raise SystemExit(0 if result.wasSuccessful() else 1)
