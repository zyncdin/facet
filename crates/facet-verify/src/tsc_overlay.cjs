// Type-checks TypeScript projects where they are, reading a transaction's staged files from an
// in-memory overlay instead of the disk. Nothing is copied and nothing is written.
//
// Run by facet as: <node|bun> tsc_overlay.cjs <request.json>
//
// request:  { repoRoot, typescript: <path of the project's typescript package>,
//             projects: [tsconfig path relative to repoRoot],
//             overlay: { <absolute path>: <content>, or null for a deleted file } }
// response: { projects: [{ tsconfig,
//             covered: [staged files the program contains],
//             diagnostics: [errors the staged files introduce],
//             existing: <count of errors that are there without them>,
//             error: <why the project could not be checked> }],
//             error: <why nothing could be checked> }
//
// TypeScript up to 6 is driven through its compiler API with a compiler host that answers from
// the overlay. TypeScript 7 (the native compiler) is driven through its API server, which
// accepts a virtual file system.
"use strict";

const fs = require("fs");
const path = require("path");
const { pathToFileURL } = require("url");

const request = JSON.parse(fs.readFileSync(process.argv[2], "utf8"));
const repoRoot = path.resolve(request.repoRoot);

let caseSensitive = process.platform !== "win32" && process.platform !== "darwin";
const slashes = (p) => p.split("\\").join("/");
const canon = (p) => {
  const full = slashes(path.resolve(p));
  return caseSensitive ? full : full.toLowerCase();
};
const repoRelative = (p) => slashes(path.relative(repoRoot, p));

// canonical path -> { file: the path as staged, text: its content, or null when deleted }
const overlay = new Map();
function loadOverlay() {
  for (const [file, text] of Object.entries(request.overlay)) {
    overlay.set(canon(file), { file: slashes(path.resolve(file)), text });
  }
}

// Two reports of the same error, wherever its line moved to.
const identity = (d) => `${d.file_path}\n${d.code}\n${d.message}`;

// ---------------------------------------------------------------------------------------------
// TypeScript up to 6: the compiler API.

function classicEngine(ts) {
  const sys = ts.sys;
  caseSensitive = sys.useCaseSensitiveFileNames;

  // File access that answers from the overlay first when `staged` is set, else from disk only.
  function fileAccess(staged) {
    const entryFor = (p) => (staged ? overlay.get(canon(p)) : undefined);
    return {
      fileExists(p) {
        const entry = entryFor(p);
        return entry ? entry.text !== null : sys.fileExists(p);
      },
      readFile(p, encoding) {
        const entry = entryFor(p);
        if (entry) return entry.text === null ? undefined : entry.text;
        return sys.readFile(p, encoding);
      },
      directoryExists(p) {
        if (sys.directoryExists(p)) return true;
        if (!staged) return false;
        const prefix = canon(p) + "/";
        for (const [key, entry] of overlay) {
          if (entry.text !== null && key.startsWith(prefix)) return true;
        }
        return false;
      },
    };
  }

  function parseConfig(configPath, staged) {
    const access = fileAccess(staged);
    let unrecoverable = null;
    const parsed = ts.getParsedCommandLineOfConfigFile(configPath, {}, {
      useCaseSensitiveFileNames: sys.useCaseSensitiveFileNames,
      getCurrentDirectory: () => repoRoot,
      readDirectory: sys.readDirectory,
      fileExists: access.fileExists,
      readFile: access.readFile,
      onUnRecoverableConfigFileDiagnostic(diagnostic) {
        unrecoverable = ts.flattenDiagnosticMessageText(diagnostic.messageText, " ");
      },
    });
    if (!parsed) throw new Error(unrecoverable || `could not read ${repoRelative(configPath)}`);
    return parsed;
  }

  function buildProgram(configPath, staged) {
    const parsed = parseConfig(configPath, staged);
    const access = fileAccess(staged);

    let rootNames = parsed.fileNames;
    if (staged) {
      const projectDir = canon(path.dirname(configPath)) + "/";
      const listed = new Set(rootNames.map(canon));
      rootNames = rootNames.filter((file) => {
        const entry = overlay.get(canon(file));
        return !entry || entry.text !== null;
      });
      // A file the transaction creates is not on disk for the config's globs to find.
      for (const [key, entry] of overlay) {
        const created = entry.text !== null && !listed.has(key) && !sys.fileExists(entry.file);
        if (created && key.startsWith(projectDir) && /\.(ts|tsx|mts|cts)$/.test(key)) {
          rootNames.push(entry.file);
        }
      }
    }

    const host = ts.createCompilerHost(parsed.options);
    const readFromDisk = host.getSourceFile.bind(host);
    host.fileExists = access.fileExists;
    host.readFile = access.readFile;
    host.directoryExists = access.directoryExists;
    // See a referenced project's sources, staged edits included, not its built declarations.
    host.useSourceOfProjectReferenceRedirect = () => true;
    host.getSourceFile = (fileName, languageVersionOrOptions, onError, shouldCreate) => {
      const entry = staged ? overlay.get(canon(fileName)) : undefined;
      if (!entry) return readFromDisk(fileName, languageVersionOrOptions, onError, shouldCreate);
      if (entry.text === null) return undefined;
      return ts.createSourceFile(fileName, entry.text, languageVersionOrOptions);
    };

    return ts.createProgram({
      rootNames,
      options: parsed.options,
      projectReferences: parsed.projectReferences,
      host,
      configFileParsingDiagnostics: parsed.errors,
    });
  }

  // A diagnostic without a file is about the project's configuration.
  function describe(diagnostic, configPath) {
    const message = ts.flattenDiagnosticMessageText(diagnostic.messageText, " ");
    const code = `TS${diagnostic.code}`;
    if (!diagnostic.file) {
      return { file_path: repoRelative(configPath), line: 1, column: 1, code, message };
    }
    const at = diagnostic.file.getLineAndCharacterOfPosition(diagnostic.start || 0);
    return {
      file_path: repoRelative(diagnostic.file.fileName),
      line: at.line + 1,
      column: at.character + 1,
      code,
      message,
    };
  }

  const errorsIn = (diagnostics, configPath) =>
    diagnostics
      .filter((d) => d.category === ts.DiagnosticCategory.Error)
      .map((d) => describe(d, configPath));

  return {
    // The configs that actually list files: a solution-style config (`files: []` plus
    // `references`) stands for the projects it references.
    leafConfigs(configPath) {
      const expand = (config, depth) => {
        const parsed = parseConfig(config, true);
        const references = parsed.projectReferences || [];
        if (parsed.fileNames.length > 0 || references.length === 0 || depth >= 3) return [config];
        const leaves = [];
        for (const reference of references) {
          const referenced = slashes(ts.resolveProjectReferencePath(reference));
          for (const leaf of expand(referenced, depth + 1)) {
            if (!leaves.includes(leaf)) leaves.push(leaf);
          }
        }
        return leaves.length > 0 ? leaves : [config];
      };
      return expand(configPath, 0);
    },

    // Every error of the project with the staged files in place.
    stagedErrors(configPath) {
      const program = buildProgram(configPath, true);
      const found = errorsIn(ts.getPreEmitDiagnostics(program), configPath);
      const covered = [];
      for (const entry of overlay.values()) {
        if (entry.text !== null && program.getSourceFile(entry.file)) {
          covered.push(repoRelative(entry.file));
        }
      }
      return { found, covered };
    },

    // The errors `files` (and the project's configuration) have without the staged files.
    errorsWithoutOverlay(configPath, files) {
      const program = buildProgram(configPath, false);
      const options = program.getCompilerOptions();
      let diagnostics = [
        ...program.getConfigFileParsingDiagnostics(),
        ...program.getOptionsDiagnostics(),
        ...program.getGlobalDiagnostics(),
      ];
      for (const file of files) {
        const source = program.getSourceFile(slashes(path.resolve(repoRoot, file)));
        if (!source) continue;
        diagnostics = diagnostics.concat(
          program.getSyntacticDiagnostics(source),
          program.getSemanticDiagnostics(source),
        );
        if (options.declaration || options.composite) {
          diagnostics = diagnostics.concat(program.getDeclarationDiagnostics(source));
        }
      }
      return errorsIn(diagnostics, configPath);
    },
  };
}

// ---------------------------------------------------------------------------------------------
// TypeScript 7: the native compiler's API server with a virtual file system.

// Reads JSON that may carry comments and trailing commas, as tsconfig files do.
function parseJsonc(text) {
  try {
    return JSON.parse(text);
  } catch {
    const plain = text
      .replace(/("(?:\\.|[^"\\])*")|\/\/[^\n]*|\/\*[\s\S]*?\*\//g, (_, string) => string || "")
      .replace(/,(\s*[}\]])/g, "$1");
    try {
      return JSON.parse(plain);
    } catch {
      return {};
    }
  }
}

async function nativeEngine(apiModule) {
  const { API } = await import(pathToFileURL(apiModule).href);

  const stagedEntry = (file) => overlay.get(canon(file));
  const readText = (file, staged) => {
    const entry = staged ? stagedEntry(file) : undefined;
    if (entry) return entry.text === null ? "" : entry.text;
    try {
      return fs.readFileSync(file, "utf8");
    } catch {
      return "";
    }
  };

  // The virtual file system: staged content for changed files, the disk for everything else.
  // Existence and directory listings are answered only when the transaction creates or
  // deletes files, since every hook costs a round trip per file the compiler touches.
  function overlayFileSystem() {
    const hooks = {
      readFile(file) {
        const entry = stagedEntry(file);
        return entry ? entry.text : undefined;
      },
    };
    const reshaped = [...overlay.values()].filter(
      (entry) => entry.text === null || !fs.existsSync(entry.file),
    );
    if (reshaped.length === 0) return hooks;

    // Directories whose listing changes, and directories that exist only in the overlay.
    const touched = new Set();
    const created = new Set();
    for (const entry of reshaped) {
      let dir = path.dirname(entry.file);
      touched.add(canon(dir));
      while (entry.text !== null && !fs.existsSync(dir) && path.dirname(dir) !== dir) {
        created.add(canon(dir));
        dir = path.dirname(dir);
        touched.add(canon(dir));
      }
    }
    hooks.fileExists = (file) => {
      const entry = stagedEntry(file);
      return entry ? entry.text !== null : undefined;
    };
    hooks.directoryExists = (dir) => (created.has(canon(dir)) ? true : undefined);
    hooks.getAccessibleEntries = (dir) => {
      const key = canon(dir);
      if (!touched.has(key)) return undefined;
      const files = new Set();
      const directories = new Set();
      try {
        for (const item of fs.readdirSync(dir, { withFileTypes: true })) {
          (item.isDirectory() ? directories : files).add(item.name);
        }
      } catch {
        // The directory exists only in the overlay.
      }
      for (const [entryKey, entry] of overlay) {
        if (!entryKey.startsWith(key + "/")) continue;
        const rest = entry.file.slice(key.length + 1).split("/");
        if (rest.length > 1) {
          if (entry.text !== null) directories.add(rest[0]);
        } else if (entry.text === null) {
          files.delete(rest[0]);
        } else {
          files.add(rest[0]);
        }
      }
      return { files: [...files], directories: [...directories] };
    };
    return hooks;
  }

  function withApi(staged, use) {
    const api = new API({ cwd: repoRoot, fs: staged ? overlayFileSystem() : undefined });
    try {
      return use(api);
    } finally {
      api.close();
    }
  }

  function withProject(configPath, staged, use) {
    return withApi(staged, (api) => {
      const snapshot = api.updateSnapshot({ openProjects: [configPath] });
      const project = snapshot.getProject(configPath);
      if (!project) throw new Error(`TypeScript did not open ${repoRelative(configPath)}`);
      return use(project);
    });
  }

  // Diagnostics of the whole project, or of one file when `file` is given.
  function diagnosticsOf(project, file) {
    const program = project.program;
    const options = project.compilerOptions || {};
    const ask = (method, ...args) =>
      typeof program[method] === "function" ? program[method](...args) : [];
    const perFile = file === undefined ? [] : [file];
    const kinds = ["getSyntacticDiagnostics", "getBindDiagnostics", "getSemanticDiagnostics"];
    if (options.declaration || options.composite) kinds.push("getDeclarationDiagnostics");
    let found = [];
    for (const kind of kinds) found = found.concat(ask(kind, ...perFile));
    return found;
  }

  const projectWide = (project) => {
    const program = project.program;
    const ask = (method) => (typeof program[method] === "function" ? program[method]() : []);
    return [
      ...ask("getConfigFileParsingDiagnostics"),
      ...ask("getProgramDiagnostics"),
      ...ask("getGlobalDiagnostics"),
    ];
  };

  // A diagnostic without a file is about the project's configuration.
  function describe(diagnostic, configPath, staged) {
    const code = `TS${diagnostic.code}`;
    const message = diagnostic.text;
    if (!diagnostic.fileName) {
      return { file_path: repoRelative(configPath), line: 1, column: 1, code, message };
    }
    const before = readText(diagnostic.fileName, staged).slice(0, diagnostic.pos);
    const lineStart = before.lastIndexOf("\n") + 1;
    return {
      file_path: repoRelative(diagnostic.fileName),
      line: before.split("\n").length,
      column: before.length - lineStart + 1,
      code,
      message,
    };
  }

  // Category 1 is "error" in every TypeScript version.
  const errorsIn = (diagnostics, configPath, staged) =>
    diagnostics.filter((d) => d.category === 1).map((d) => describe(d, configPath, staged));

  function referencedConfigs(configPath) {
    const config = parseJsonc(readText(configPath, true));
    const references = Array.isArray(config.references) ? config.references : [];
    return references
      .filter((reference) => reference && typeof reference.path === "string")
      .map((reference) => {
        const target = path.resolve(path.dirname(configPath), reference.path);
        return slashes(target.endsWith(".json") ? target : path.join(target, "tsconfig.json"));
      });
  }

  return {
    leafConfigs(configPath) {
      return withApi(true, (api) => {
        const expand = (config, depth) => {
          const references = depth < 3 ? referencedConfigs(config) : [];
          if (references.length === 0) return [config];
          if (api.parseConfigFile(config).fileNames.length > 0) return [config];
          const leaves = [];
          for (const referenced of references) {
            for (const leaf of expand(referenced, depth + 1)) {
              if (!leaves.includes(leaf)) leaves.push(leaf);
            }
          }
          return leaves.length > 0 ? leaves : [config];
        };
        return expand(configPath, 0);
      });
    },

    stagedErrors(configPath) {
      return withProject(configPath, true, (project) => {
        const names = new Set(project.program.getSourceFileNames().map(canon));
        const covered = [];
        for (const [key, entry] of overlay) {
          if (entry.text !== null && names.has(key)) covered.push(repoRelative(entry.file));
        }
        const diagnostics = projectWide(project).concat(diagnosticsOf(project));
        return { found: errorsIn(diagnostics, configPath, true), covered };
      });
    },

    errorsWithoutOverlay(configPath, files) {
      return withProject(configPath, false, (project) => {
        const names = new Set(project.program.getSourceFileNames().map(canon));
        let diagnostics = projectWide(project);
        for (const file of files) {
          const absolute = slashes(path.resolve(repoRoot, file));
          if (!names.has(canon(absolute))) continue;
          diagnostics = diagnostics.concat(diagnosticsOf(project, absolute));
        }
        return errorsIn(diagnostics, configPath, false);
      });
    },
  };
}

// ---------------------------------------------------------------------------------------------

async function loadEngine(packageDir) {
  let classic;
  try {
    classic = require(packageDir);
  } catch {
    classic = undefined;
  }
  if (classic && typeof classic.createProgram === "function") return classicEngine(classic);
  const apiModule = path.join(packageDir, "dist", "api", "sync", "api.js");
  if (fs.existsSync(apiModule)) return nativeEngine(apiModule);
  let version = "unknown";
  try {
    version = JSON.parse(fs.readFileSync(path.join(packageDir, "package.json"), "utf8")).version;
  } catch {
    // Keep "unknown".
  }
  throw new Error(`TypeScript ${version} offers no API that facet can type-check through`);
}

function checkConfig(engine, configPath) {
  const { found, covered } = engine.stagedErrors(configPath);
  const diagnostics = [];
  let existing = 0;
  if (found.length > 0) {
    let before = [];
    try {
      const files = new Set(found.map((d) => d.file_path));
      before = engine.errorsWithoutOverlay(configPath, files);
    } catch {
      // The project itself is new, so nothing predates the staged files.
    }
    const left = new Map();
    for (const d of before) left.set(identity(d), (left.get(identity(d)) || 0) + 1);
    for (const d of found) {
      const count = left.get(identity(d)) || 0;
      if (count > 0) {
        left.set(identity(d), count - 1);
        existing += 1;
      } else {
        diagnostics.push(d);
      }
    }
  }
  return { covered, diagnostics, existing };
}

async function main() {
  const engine = await loadEngine(request.typescript);
  loadOverlay();
  const projects = [];
  for (const tsconfig of request.projects) {
    const report = { tsconfig, covered: [], diagnostics: [], existing: 0 };
    try {
      const configPath = slashes(path.resolve(repoRoot, tsconfig));
      for (const leaf of engine.leafConfigs(configPath)) {
        const checked = checkConfig(engine, leaf);
        for (const file of checked.covered) {
          if (!report.covered.includes(file)) report.covered.push(file);
        }
        report.diagnostics.push(...checked.diagnostics);
        report.existing += checked.existing;
      }
    } catch (error) {
      report.error = String((error && error.message) || error);
    }
    projects.push(report);
  }
  return { projects };
}

main().then(
  (report) => process.stdout.write(JSON.stringify(report)),
  (error) => {
    const reason = String((error && error.message) || error);
    process.stdout.write(JSON.stringify({ projects: [], error: reason }));
  },
);
