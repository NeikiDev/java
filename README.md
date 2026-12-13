# Java for Zed: JDTLS + IntelliJ

Java support for [Zed](https://zed.dev) with a choice of two language servers:

- **JDTLS** (Eclipse), free and the default. This is exactly what the [official Java extension](https://github.com/zed-extensions/java) does.
- **IntelliJ**, the engine behind JetBrains' ["Java and Kotlin by IntelliJ IDEA"](https://www.jetbrains.com/help/intellij-vscode/About-instance.html). You get IntelliJ's completion, inspections, quick fixes, refactorings, Spring support and debugger inside Zed.

This is an unofficial fork of [zed-extensions/java](https://github.com/zed-extensions/java). Everything the official extension does still works.

> [!IMPORTANT]
> - This project is **not affiliated with JetBrains or Zed Industries**.
> - The IntelliJ language server is **proprietary** JetBrains software. Using it needs an **IntelliJ IDEA Ultimate subscription**. A 30-day trial is available.
> - The extension downloads the server **directly from JetBrains**. This repository does not contain or redistribute it.
> - Zed is not an officially supported editor for the IntelliJ server.

## What works with IntelliJ

Tested with Maven, Spring Boot 4.2 and JPA:

| | |
|---|---|
| ✅ | Completion with auto import (`List (java.util)`) |
| ✅ | Parameter names when a method or constructor is completed: `findByName(firstName, lastName)`, `new Person(name, age)`, `tab` jumps to the next one, like JDTLS |
| ✅ | A `;` after a completed `void` method at the end of a statement (`termin.setStart(start);`), like JDTLS, but not inside `if (...)`, arguments or lambdas passed as arguments |
| ✅ | Snippets: `sout`, `fori`, `iter`, `psvm` and more, and `class`, `interface`, `record`, `enum` in a new file |
| ✅ | Generate getters and setters, constructors (all fields, final fields, none), `equals()` and `hashCode()`, a builder, `toString()` from the code actions menu |
| ✅ | "Add unimplemented methods": add the missing methods of an interface or abstract class from the code actions menu, as in JDTLS |
| ✅ | Javadoc: type `/**` above a method and get `@param`, `@return` and `@throws` |
| ✅ | IntelliJ inspections, quick fixes, rename, find references, formatting |
| ✅ | Renaming a class renames its file too, also when only the case changes (`PersonDTO` → `PersonDto`) on macOS and Windows |
| ✅ | `TODO`, `FIXME` and `XXX` comments in the diagnostics panel, like with JDTLS |
| ✅ | Go to definition into the JDK and your dependencies (classes without sources open as a signature stub) |
| ✅ | Debugging `main` methods and single tests (also Spring Boot apps) |
| ✅ | Lombok: completion, diagnostics and navigation for generated members, without extra setup |
| ✅ | Spring: "Could not autowire" warnings, wrong Spring Data query methods |
| ✅ | JPQL completion inside `@Query` |
| ✅ | Spring Data method name completion (`findByEmailAnd…`) |
| ✅ | `application.properties` and `application.yml`: completion of Spring Boot keys, go to definition on a key (properties) |
| ✅ | Maven or Gradle import progress in the status bar |
| ✅ | `pom.xml`: completion of `groupId`, `artifactId` and `version` from your local Maven repository, and of `${...}` properties |
| ✅ | Clickable stack traces in the debug console: frames of your code link to the file and line |
| ✅ | Go to test, and from a test to the class it tests, from the code actions menu |
| ✅ | Typing input (`System.in`) into a program started with the debugger, in the debug console |
| ✅ | The IntelliJ server download is checked against the SHA-256 JetBrains publishes before it is unpacked |
| ✅ | Refactorings that ask for a choice or for options (Extract method, Change signature, which import), and the list of conflicts before a change, as notifications with buttons |
| ✅ | "Reload project" after a change to `pom.xml` or `build.gradle`, without restarting the server, from the code actions menu or the message after a failed import |
| ✅ | A failed import shows its first error lines, and errors with a line number are marked in `pom.xml` or `build.gradle` |
| ❌ | Clearing the server's caches from Zed (delete the index folder by hand, see [Troubleshooting](docs/intellij.md#troubleshooting)); the server cannot do it while it runs |
| ❌ | IntelliJ tools for the AI agent: find usages, refactorings, diagnostics, Spring and the debugger |

❌ means planned but not built yet, see the [Roadmap](#roadmap). The full list and the reasons are in [docs/intellij.md](docs/intellij.md#what-works-and-what-does-not).

## Setup

### 1. What you need

- **Zed 1.30 or newer** (tested with 1.30.2)
- **Rust**, installed with [rustup](https://rustup.rs). Zed uses it to build the extension.
- **Maven or Gradle** for your projects. Check with `mvn -v` or `gradle -v`. The IntelliJ server does not bring its own Maven.
- **A JDK** for your projects
- **About 3 GB** of free disk space (server and indexes)
- **An IntelliJ IDEA Ultimate license or trial**

### 2. Install the extension

```sh
git clone https://github.com/NeikiDev/java.git zed-java-intellij
```

In Zed, open the command palette (`cmd-shift-p` on macOS, `ctrl-shift-p` on Linux and Windows), run **`zed: install dev extension`** and select the `zed-java-intellij` folder. The first build takes a minute.

This extension has the same id as the official Java extension, so it **replaces** it while installed. To go back, uninstall it and install "Java" from the extension store again.

### 3. Read the JetBrains User Agreement

The server is covered by the [JetBrains User Agreement](https://www.jetbrains.com/legal/docs/toolbox/user/). By setting `accept_eula` in the next step, you accept it.

### 4. Turn IntelliJ on

Open your Zed settings (`zed: open settings`) and add:

```jsonc
{
  "languages": {
    "Java": {
      "language_servers": ["intellij", "!jdtls", "..."],
      "debuggers": ["intellij_jvm"]
    },
    "Properties": {
      "language_servers": ["intellij", "..."]
    },
    "YAML": {
      "language_servers": ["intellij", "..."]
    },
    "XML": {
      "language_servers": ["intellij", "..."]
    }
  },
  "lsp": {
    "intellij": {
      "settings": {
        "accept_eula": true,
        "data_sharing": "none"
      }
    }
  }
}
```

The `YAML` part is for `application.yml`. The `XML` part is for `pom.xml` and needs Zed's XML extension, see [Maven pom.xml files](docs/intellij.md#maven-pomxml-files). Leave it out if you do not want it.

Want IntelliJ only in some projects? Put the `languages` part into `.zed/settings.json` of those projects instead.

### 5. Open a project

Open a Maven or Gradle project and a `.java` file. The first start downloads the server (about 390 MB) and indexes your project. You can watch the progress in the status bar.

### 6. Activate your license

After the download, open a terminal. First save the server path:

```sh
# macOS
IJ=$(echo ~/Library/Application\ Support/Zed/extensions/work/java/intellij/*/server/bin/intellij-server)

# Linux
IJ=$(echo ~/.local/share/zed/extensions/work/java/intellij/*/server/bin/intellij-server)
```

Then pick one:

```sh
"$IJ" license login    # sign in with your JetBrains account (if you have a subscription)
"$IJ" license trial    # or start a free trial
```

Check it worked with `"$IJ" license status`. Then run **`editor: restart language server`** in Zed. Done!

Other ways (license file, company license server, Windows) are described in [docs/intellij.md](docs/intellij.md#license).

### Updating

The IntelliJ server updates itself (checked at most once a day). The extension does not, because it is installed as a dev extension. To update it:

```sh
cd zed-java-intellij
git pull
```

Then click **Rebuild** next to the extension in Zed's extensions panel (`zed: extensions`).

## Settings

Everything goes under `lsp.intellij.settings` in your Zed settings. Only `accept_eula` is required. After changing a setting, run `editor: restart language server`. Most settings under "Project and editor" also apply without a restart, see there.

**General**

| Setting | Example | What it does |
|---|---|---|
| `accept_eula` | `true` | Accepts the JetBrains User Agreement shipped with the server, including versions installed by later updates. Without it the server does not start. |
| `data_sharing` | `"none"` | What the server sends to JetBrains: `"none"` (default), `"anonymous"`, `"test"` or `"full"`. |
| `region` | `"europe"` | Region for product terms and data processing: `africa`, `americas`, `apac`, `china`, `europe`, `middle_east` or `oceania`. |
| `jvm_args` | `["-Xmx1g"]` | JVM options for the server, for example a lower or higher memory limit (default 2 GB). |
| `check_updates` | `"always"` | When to look for a new server version: `"always"` (default, at most once a day), `"once"` or `"never"`. |
| `system_path` | `"/path/to/dir"` | Absolute path where the per-project server folders go. Default: your OS cache folder. |
| `guess_method_arguments` | `"off"` | What goes between the parentheses of a method picked from the completion list: `"insertParameterNames"` (default, the parameter names as placeholders, see [Parameter names in completion](docs/intellij.md#parameter-names-in-completion)) or `"off"` (empty parentheses, as the server sends them). |
| `todo_tags` | `["TODO", "FIXME"]` | Comment tags shown as diagnostics (see [TODO comments](docs/intellij.md#todo-comments)). Default: `["TODO", "FIXME", "XXX"]`. `[]` turns them off. |
| `interactive_refactorings` | `false` | Whether refactorings and quick fixes may ask for a choice, for options or to confirm conflicts (see [Refactorings that ask questions](docs/intellij.md#refactorings-that-ask-questions)). Default: `true`. `false` keeps the server from asking and from computing code actions lazily. |

**License** (details in [docs/intellij.md](docs/intellij.md#license))

| Setting | Example | What it does |
|---|---|---|
| `license_file` | `"~/idea.key"` | Use a license key file. While it is set, the server uses only this file. |
| `license_server` | `"https://license.example"` | Company license server (floating licenses). |
| `ca_certificates` | `["/path/ca.pem"]` | Extra CA certificates (PEM or DER), for a license server or TLS proxy with a private company CA. |

**Project and editor**

These use the same keys as the JetBrains VS Code extension.

| Setting | Example | What it does |
|---|---|---|
| `intellij.buildTool` | `"gradle"` | Which build tool to import with when a project has both Maven and Gradle files. |
| `intellij.jdkForSymbolResolution` | `"/path/to/jdk"` | The JDK the server resolves your code against, if it picks the wrong one. |
| `intellij.projects` | `[]` | Externally configured projects. |
| `intellij.completion` | `{ "caseSensitivity": "firstLetter" }` | How strictly completion matches upper and lower case. |
| `intellij.bazel.projectview` | `"tools/ide.bazelproject"` | The `.bazelproject` file to import a Bazel project with, relative to the project folder (or absolute, `~` works). Default: the server picks one itself. |
| `intellij.bazel.build` | `false` | `false` imports a Bazel project with `bazel build --nobuild` (loading and analysis only). Default: `true`. |
| `intellij.workspace.reloadOnBuildFileSave` | `"prompt"` | What happens when one of the settings above that the server reads at its start changes: `"always"` (default) reloads the project with the new values, `"prompt"` asks first, `"never"` does nothing until you reload the project yourself or restart. See [Settings changes while the server runs](docs/intellij.md#settings-changes-while-the-server-runs). |
| `jetbrains.java.hints.types.local variable` | `false` | Inlay hint for the type of `var` variables. |
| `jetbrains.java.hints.types.call chain` | `false` | Inlay hints for the types in a chain of method calls. |
| `jetbrains.java.hints.settings.method parameter` | `false` | Inlay hints for parameter names at call sites. |
| `jetbrains.java.settings.types.lambda parameter` | `false` | Inlay hints for the types of lambda parameters. |
| `jetbrains.java.hints.collapse complex types` | `false` | Shorten long generic types in inlay hints. |

The inlay hint settings are on by default and are read live. The server reads the other settings in this group when it starts. When you change one of them while it runs, the proxy asks the server to reload the project with the new values (see `intellij.workspace.reloadOnBuildFileSave`). `intellij.completion` still needs a restart, as in JetBrains' VS Code extension.

**Development**

| Setting | Example | What it does |
|---|---|---|
| `lsp_proxy_path` | `"/path/to/intellij-lsp-proxy"` | Use a locally built `intellij-lsp-proxy` instead of the downloaded one. |
| `intellij_server_path` | `"/path/to/server-root"` | Use your own server installation instead of the managed download. Must be the folder that contains `bin/intellij-server` and `EULA.txt`. |
| `eula_hash` | `"0123456789abcdef"` | Only with `intellij_server_path`: the first 16 hex digits of the SHA-256 of its `EULA.txt` (`shasum -a 256 EULA.txt \| cut -c1-16`). |

All of them in one block:

```jsonc
"lsp": {
  "intellij": {
    "settings": {
      // Required. `true` accepts the JetBrains User Agreement shipped with
      // the server build in use, including builds installed by later updates.
      "accept_eula": true,

      // Privacy and region. Defaults: "none" and no region.
      "data_sharing": "none",       // "none" | "anonymous" | "test" | "full"
      "region": "europe",           // africa | americas | apac | china | europe | middle_east | oceania

      // License (see "License" below).
      "license_file": "/path/to/license.key",        // INTELLIJ_SERVER_LICENSE_FILE
      "license_server": "https://license.example",   // JETBRAINS_LICENSE_SERVER (floating licenses)
      // Extra CA certificates (PEM or DER) the server trusts, for example
      // the private CA of a company license server or TLS proxy.
      "ca_certificates": ["/path/to/company-ca.pem"],

      // JVM options for the server itself.
      "jvm_args": ["-Xmx4g"],

      // Where the per-project server folders go. Default: your OS cache folder.
      "system_path": "/path/to/intellij-system",

      // Update checks for the server download: "always" (default, at most
      // once a day) | "once" | "never".
      "check_updates": "always",

      // What goes between the parentheses of a completed method:
      // "insertParameterNames" (default) | "off".
      "guess_method_arguments": "insertParameterNames",

      // Comment tags shown as diagnostics. Default: ["TODO", "FIXME", "XXX"].
      // [] turns them off.
      "todo_tags": ["TODO", "FIXME", "XXX"],

      // Let refactorings ask for a choice, options or to confirm conflicts,
      // as notifications. Default: true.
      "interactive_refactorings": true,

      // Use a locally built intellij-lsp-proxy instead of the downloaded one.
      "lsp_proxy_path": "/path/to/intellij-lsp-proxy",

      // Use your own server installation instead of the managed download.
      // It must point at the folder that contains bin/intellij-server and EULA.txt.
      "intellij_server_path": "/path/to/intellij-server-root",
      // Only needed with intellij_server_path: the first 16 hex digits of
      // the SHA-256 of its EULA.txt (shasum -a 256 EULA.txt | cut -c1-16).
      "eula_hash": "…",

      // Server settings, using the same keys as the VS Code extension.
      // Read when the server starts. A change while it runs reloads the
      // project (see intellij.workspace.reloadOnBuildFileSave), except
      // for intellij.completion, which needs a restart:
      "intellij.buildTool": "gradle",                 // when both Maven and Gradle files exist
      "intellij.jdkForSymbolResolution": "/path/to/jdk",
      "intellij.projects": [],                        // externally configured projects
      "intellij.completion": { "caseSensitivity": "firstLetter" },
      "intellij.bazel.projectview": "tools/ide.bazelproject", // relative to the project folder
      "intellij.bazel.build": true,                   // false: bazel build --nobuild
      // What a change of the settings above does while the server runs:
      // "always" (default, reload the project) | "prompt" | "never".
      "intellij.workspace.reloadOnBuildFileSave": "always",
      // Read live:
      "jetbrains.java.hints.types.local variable": false
    }
  }
}
```

The server itself is turned on per language, not here: see [step 4](#4-turn-intellij-on) for `Java`, [Spring Boot properties files](docs/intellij.md#spring-boot-properties-files) for `.properties` files and [Maven pom.xml files](docs/intellij.md#maven-pomxml-files) for `pom.xml`.

## Try it

The [`examples/`](examples) folder has three small projects with a checklist each:

- [`examples/basic`](examples/basic): plain Java with Maven, Gson and JUnit
- [`examples/spring-boot`](examples/spring-boot): Spring Boot 4.2 with JPA, H2 and a REST controller
- [`examples/lombok`](examples/lombok): Lombok's `@Data`, `@Value`, `@Builder`, `@Slf4j` and more, see [Lombok](docs/intellij.md#lombok)

All of them already switch to IntelliJ in their `.zed/settings.json`. Open one in Zed and follow its `TESTING.md`.

## Roadmap

Unless its status says otherwise, none of this is built yet. "Seen" means the server or JetBrains' own VS Code extension (version 1.0.162) uses the feature, but it has not been tried from Zed. "Tried" means the command was called and returned useful data.

### Planned

In the order we want to build them:

| Feature | What the server offers | Status |
|---|---|---|
| Reload the project, clear caches, build errors | `intellij/reloadWorkspace`, `intellij/workspaceImportStatus` (also asks which build tool to use when a project has more than one) and `intellij/importLog` with a "failed" flag | Built, not yet tried with the server: reload, error lines and diagnostics, see [Reloading the project](docs/intellij.md#reloading-the-project). Clearing the caches is not possible from the proxy: JetBrains' extension deletes the index folder while the server is stopped |
| IntelliJ tools for the AI agent | 23 tools reachable through the server. JetBrains' extension also bundles an `ide` command line tool for agents: find symbol, usages, implementations, rename, move file, diagnostics, reformat, Spring beans, endpoints and config keys, and the debugger (stack, variables, evaluate) | Tried: the list of server tools is returned. Would need a bridge to a Zed context server |

### Ideas

| Idea | What the server offers | Status |
|---|---|---|
| Values and hover in `application.properties` | Type, default value and the values set in the project for each key (`intellij.spring.boot.configValues`) | Tried: no list of allowed values, so only booleans and existing values could be offered |
| More in `pom.xml` | Nothing: the server answers every request in a `pom.xml` with an empty result | Tried. Go to definition on a dependency and artifacts that are not in the local repository would have to be built in the proxy |
| Kotlin in mixed Java and Kotlin projects | A Kotlin plugin, Kotlin debug support and Kotlin inlay hint settings (`jetbrains.kotlin.hints.*`) | Seen. Only useful when a project mixes both languages, for navigation between them. For Kotlin alone, Zed's Kotlin extension with JetBrains' free `kotlin-lsp` is the better choice. Breakpoints in `.kt` files with `intellij_jvm` are not tested yet |
| Spring XML files | An XML plugin | Seen |
| Bazel projects | A Bazel plugin; the `intellij_bazel` debug adapter is already wired up | Seen, never tested with a Bazel project |
| Run tests without the debugger, with results | Test discovery per file and module, used today only for the debug buttons | Tried for discovery. Zed has no test results view for extensions |
| Test coverage | Coverage runs, used by JetBrains' extension | Seen. Zed has no coverage view |
| Spring beans and endpoints | Lists of beans and HTTP endpoints with their locations (`intellij.spring.beans`, `intellij.spring.endpoints`) | Tried. Needs a place in Zed to show them |

Want one of these, or something else? [Open an issue](https://github.com/NeikiDev/java/issues). Features the server itself lacks are better requested from JetBrains.

## Something does not work?

| Problem | Fix |
|---|---|
| `Cannot run program "mvn"`, dependencies unknown | Install Maven, then **quit Zed completely** and open it again |
| `Another language server already uses the instance directory` | Wait a few seconds, then `editor: restart language server` |
| A dependency added to `pom.xml` is unknown | Pick "Reload project" from the code actions menu, see [Reloading the project](docs/intellij.md#reloading-the-project) |
| Asks you to set `accept_eula` | Do step 3 and 4 |
| Starts, but nothing works | Activate your license (step 6) |
| High CPU or memory use | Normal for some minutes after opening a project (indexing). Set a memory limit with `jvm_args`, see [Resource use](docs/intellij.md#resource-use) |

Logs: `dev: open language server logs` → `intellij`. More help in [docs/intellij.md](docs/intellij.md#troubleshooting). If you are still stuck, [open an issue](https://github.com/NeikiDev/java/issues).

## Documentation

- [docs/intellij.md](docs/intellij.md): all IntelliJ settings, licensing, debugging, troubleshooting
- [docs/jdtls.md](docs/jdtls.md): JDTLS mode, Gradle build files, formatters, debugger (upstream docs)
- [docs/releasing.md](docs/releasing.md): how to publish a release (maintainers)

## Building the proxy yourself

The extension downloads a small helper program for each server from this repository's releases: `intellij-lsp-proxy` for IntelliJ, `java-lsp-proxy` for JDTLS. To build them yourself (you need Rust):

```sh
cargo build --release -p intellij-lsp-proxy -p java-lsp-proxy
```

Then point the extension to them, each in its server's settings:

```jsonc
"lsp": {
  "intellij": { "settings": { "lsp_proxy_path": "/absolute/path/to/target/release/intellij-lsp-proxy" } },
  "jdtls": { "settings": { "lsp_proxy_path": "/absolute/path/to/target/release/java-lsp-proxy" } }
}
```

`just proxy-install` builds both and copies them into the extension's folder instead.

## How downloads are checked

| Download | Check |
|---|---|
| `java-lsp-proxy`, `intellij-lsp-proxy`, `gradle-lsp-bridge` | SHA-256 from [`release-checksums.json`](release-checksums.json), recorded by the release workflow |
| IntelliJ server | Over HTTPS, the version that JetBrains' newest extension on Open VSX pins. The version name is checked before it is used in a path or URL. The archive's SHA-256 must match the `.sha256` file JetBrains publishes next to it before it is unpacked. Servers installed before this check are kept as they are, see [Download check](docs/intellij.md#download-check) |
| JDTLS, Lombok, JDK, java-debug, Java Test Runner, Gradle Language Server | Downloaded over HTTPS as in upstream, without a checksum |

A download that does not match its checksum is deleted and not started. Restarting the language server downloads it again (the IntelliJ server after an hour at the earliest). A path you set yourself (`lsp_proxy_path`, `intellij_server_path` and others) is used as it is.

## Changes compared to upstream

This fork is based on [zed-extensions/java](https://github.com/zed-extensions/java) `v6.8.31` and adds:

- The opt-in `intellij` language server: download, license and privacy settings, configuration
- IntelliJ debug adapters (`intellij_jvm`, `intellij_gradle`, `intellij_bazel`) and gutter debugging of mains and tests
- A proxy of its own for IntelliJ (`intellij-lsp-proxy`, in `crates/intellij-proxy`), next to the JDTLS proxy, which stays close to upstream. Both share `crates/proxy-common`. The IntelliJ proxy adds: library sources from `jar:` links, stubs for classes without sources, hover links, a debug relay, key completion in `application.properties`, dependency completion in `pom.xml`, Spring Data method name completion, templates for new Java files, code actions that generate getters, setters, constructors, `equals()` and `hashCode()` (leaving out what Lombok writes), Javadoc completion after `/**`, "Add unimplemented methods", go to test, the questions of refactorings as notifications, clickable stack traces in the debug console, input for debugged programs, and file renames when a class rename only changes case
- Completion labels that show the package (`List (java.util)`), with rarely wanted types (`java.awt`, JDK internals) sorted last
- Parameter names as placeholders in methods and constructors picked from the completion list, as JDTLS inserts them, a `;` after `void` methods that end a statement, and items the server lists twice shown once
- Native binaries downloaded from this repository's releases and checked against SHA-256 checksums, and the IntelliJ server archive checked against the SHA-256 JetBrains publishes

## Credits

- This fork's IntelliJ support was written by [NeikiDev](https://github.com/NeikiDev) together with [Claude](https://claude.com/claude-code), Anthropic's AI model, which also reviewed and security-tested it
- [zed-extensions/java](https://github.com/zed-extensions/java) and all its contributors, for the extension this fork is based on
- [tartarughina](https://github.com/tartarughina/java/tree/jetbrains-lsp), for the original IntelliJ integration this fork builds on
- [iainh/intellij-lsp](https://github.com/iainh/intellij-lsp), for showing how to run the server outside VS Code

## License

The code in this repository is licensed under the [Apache License 2.0](LICENSE).

The IntelliJ language server is not part of this repository. It is governed by the [JetBrains User Agreement](https://www.jetbrains.com/legal/docs/toolbox/user/). IntelliJ and IntelliJ IDEA are trademarks of JetBrains s.r.o.
