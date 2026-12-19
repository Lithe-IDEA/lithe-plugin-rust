// Integration checks of the release archives, after scripts/package.mjs. They
// check every archive dist/ holds, so a local run that packaged only darwin
// checks that one; CI and the release package all five.
import test from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";

const id = "io.github.lithe-idea.rust-support";
const source = JSON.parse(readFileSync(`${id}/plugin.json`, "utf8"));
const version = source.version;
const UNIVERSAL = 0xcafebabe;
const CPU_X86_64 = 0x01000007;
const CPU_ARM64 = 0x0100000c;
const archives = [
  { platform: "darwin", program: "bin/backend" },
  { platform: "windows-x64", program: "bin/backend.exe", machine: 0x8664 },
  { platform: "windows-arm64", program: "bin/backend.exe", machine: 0xaa64 },
  { platform: "linux-x64", program: "bin/backend", elfMachine: 0x3e },
  { platform: "linux-arm64", program: "bin/backend", elfMachine: 0xb7 },
]
  .map((archive) => ({ ...archive, path: resolve(`dist/rust-support-${version}-${archive.platform}.zip`) }))
  .filter((archive) => existsSync(archive.path));

const unzip = (archive, args) => execFileSync("unzip", [...args, archive.path], { timeout: 10_000, maxBuffer: 16 * 1024 * 1024 });
const read = (archive, path) => execFileSync("unzip", ["-p", archive.path, `${id}/${path}`], { timeout: 10_000, maxBuffer: 16 * 1024 * 1024 });
const entries = (archive) => unzip(archive, ["-Z1"]).toString("utf8").trim().split("\n");

/** `manifest` with every packaged launch of the backend set to `path`. */
function withBackendPath(manifest, path) {
  const copy = structuredClone(manifest);
  copy.backend.launch.path = path;
  for (const system of copy.buildSystems) system.provider.launch.path = path;
  return copy;
}

const PT_INTERP = 3;

/** The type of each program header of a 64-bit little-endian ELF program. */
function elfProgramHeaderTypes(program) {
  const offset = Number(program.readBigUInt64LE(32));
  const size = program.readUInt16LE(54);
  const count = program.readUInt16LE(56);
  return Array.from({ length: count }, (_, index) => program.readUInt32LE(offset + index * size));
}

const HOST_OWNED_LSP_METHODS = new Set([
  "initialize",
  "initialized",
  "shutdown",
  "exit",
  "textDocument/didOpen",
  "textDocument/didChange",
  "textDocument/didClose",
  "textDocument/didSave",
  "textDocument/willSave",
  "textDocument/willSaveWaitUntil",
  "workspace/didChangeWorkspaceFolders",
]);

test("dist holds an archive to check", () => {
  assert.ok(archives.length > 0, `no dist/rust-support-${version}-*.zip; run node scripts/package.mjs`);
});

test("languageServers declare no host-owned LSP methods", () => {
  for (const [index, server] of (source.languageServers ?? []).entries()) {
    for (const field of ["forwardNotifications", "requestMethods"]) {
      for (const method of server[field] ?? []) {
        assert.ok(
          !method.startsWith("$/") && !HOST_OWNED_LSP_METHODS.has(method),
          `languageServers[${index}].${field} must not declare host-owned method ${method}`,
        );
      }
    }
  }
});

test("CodeLLDB is downloaded on first use, not packaged", () => {
  const installer = source.commandInstallers.find((entry) => entry.id === "codelldb");
  assert.ok(installer, "plugin.json declares the codelldb command installer");
  for (const artifact of installer.download.artifacts) {
    assert.match(artifact.url, new RegExp(`^https://github\\.com/vadimcn/codelldb/releases/download/v${installer.download.version.replaceAll(".", "\\.")}/`));
    assert.match(artifact.sha256, /^[0-9a-f]{64}$/);
  }
  for (const archive of archives) {
    assert.ok(!entries(archive).some((entry) => /codelldb|\.vsix$|liblldb/i.test(entry)), `${archive.platform} carries no CodeLLDB file`);
  }
});

for (const archive of archives) {
  test(`${archive.platform}: plugin.json is the source one, launching ${archive.program}`, () => {
    const manifest = JSON.parse(read(archive, "plugin.json"));
    assert.equal(manifest.backend.launch.path, archive.program);
    for (const system of manifest.buildSystems) assert.equal(system.provider.launch.path, archive.program, `${system.id} provider`);
    assert.deepEqual(withBackendPath(manifest, source.backend.launch.path), source);
  });

  test(`${archive.platform}: the backend is an executable for the platform, with its notices`, () => {
    const listing = execFileSync("unzip", ["-Z", archive.path, `${id}/${archive.program}`], { encoding: "utf8", timeout: 10_000 });
    assert.match(listing, /^-rwxr-xr-x/, "the archive keeps the program's mode");
    const program = read(archive, archive.program);
    if (archive.elfMachine !== undefined) {
      assert.equal(program.toString("latin1", 0, 4), "\x7fELF");
      assert.equal(program[4], 2, "a 64-bit ELF program");
      assert.equal(program[5], 1, "little-endian");
      assert.equal(program.readUInt16LE(18), archive.elfMachine, "the ELF machine of the platform");
      assert.ok(!elfProgramHeaderTypes(program).includes(PT_INTERP), "statically linked, with no dynamic loader to find");
    } else if (archive.machine === undefined) {
      assert.equal(program.readUInt32BE(0), UNIVERSAL, "a universal Mach-O binary");
      const count = program.readUInt32BE(4);
      const cpus = Array.from({ length: count }, (_, index) => program.readUInt32BE(8 + index * 20)).sort();
      assert.deepEqual(cpus, [CPU_X86_64, CPU_ARM64].sort(), "slices for Intel and Apple Silicon");
    } else {
      assert.equal(program.toString("latin1", 0, 2), "MZ");
      const header = program.readUInt32LE(0x3c);
      assert.equal(program.toString("latin1", header, header + 4), "PE\0\0");
      assert.equal(program.readUInt16LE(header + 4), archive.machine, "the PE machine of the platform");
    }
    assert.match(read(archive, "THIRD_PARTY_LICENSES.txt").toString("utf8"), /^lithe-plugin-sdk .* \(Apache-2\.0\)/m);
    assert.ok(!entries(archive).some((entry) => entry.includes("backend/") || entry.endsWith(".rs") && !entry.includes("/templates/")), "no backend sources");
  });

  test(`${archive.platform}: the project templates and icons are packaged`, () => {
    const listed = new Set(entries(archive));
    for (const path of [
      "templates/rust/package/Cargo.toml",
      "templates/rust/package/dot-gitignore",
      "templates/rust/binary/src/main.rs",
      "templates/rust/library/src/lib.rs",
      "icons/rust.svg",
      "icons/rust-dark.svg",
      "icons/NOTICE",
      "l10n/zh-Hans.json",
    ]) {
      assert.ok(listed.has(`${id}/${path}`), `${path} is in the archive`);
    }
  });
}

for (const archive of archives.filter((entry) => entry.platform.startsWith("windows"))) {
  test(`${archive.platform}: the Rust tools resolve to .exe programs`, () => {
    const manifest = JSON.parse(read(archive, "plugin.json"));
    for (const tool of manifest.toolDefinitions) {
      const forWindows = (list) => list.filter((entry) => entry.platforms?.includes("windows")).map((entry) => entry.path);
      assert.deepEqual(forWindows(tool.executableLayouts), [`bin/${tool.id}.exe`], tool.id);
      assert.deepEqual(forWindows(tool.executables), [`bin/${tool.id}.exe`], tool.id);
    }
  });

  test(`${archive.platform}: every archive entry can be extracted on Windows`, () => {
    const seen = new Set();
    for (const entry of entries(archive)) {
      for (const part of entry.replace(/\/$/, "").split("/")) {
        assert.doesNotMatch(part, /[<>:"\\|?*\x00-\x1f]|[. ]$/, `${entry} has a name Windows refuses`);
        assert.doesNotMatch(part, /^(con|prn|aux|nul|com\d|lpt\d)(\.|$)/i, `${entry} uses a reserved Windows name`);
      }
      const folded = entry.toLowerCase();
      assert.ok(!seen.has(folded), `${entry} differs from another entry only in case`);
      seen.add(folded);
    }
  });
}
