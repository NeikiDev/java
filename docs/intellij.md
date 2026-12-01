# IntelliJ language server: full reference

This page explains everything about the IntelliJ mode in detail. For a quick setup, see the [README](../README.md).

- [How it works](#how-it-works)
- [Turning it on](#turning-it-on)
- [All settings](#all-settings)
- [License](#license)
- [Build tools and JDKs](#build-tools-and-jdks)
- [Library sources](#library-sources)
- [Spring Boot properties files](#spring-boot-properties-files)
- [Debugging and tests](#debugging-and-tests)
- [What works and what does not](#what-works-and-what-does-not)
- [Troubleshooting](#troubleshooting)
- [Files on disk](#files-on-disk)

## How it works

```
Zed  ──LSP──>  java-lsp-proxy  ──LSP──>  intellij-server
                  │
                  ├─ turns jar: library links into real files Zed can open
                  ├─ rewrites IntelliJ hover links into links Zed can follow
                  └─ relays the debugger and fixes its source paths
```

- **intellij-server** is the engine behind JetBrains' "Java and Kotlin by IntelliJ IDEA" extension for VS Code. The extension downloads it directly from `download.jetbrains.com` (about 390 MB, about 1.6 GB unpacked). The version is the one pinned by the latest JetBrains extension on [Open VSX](https://open-vsx.org/extension/JetBrains/intellij-server).
- **java-lsp-proxy** is a small native program from this repository. It is downloaded from this repository's GitHub releases, or you build it yourself (see [Building the proxy](../README.md#building-the-proxy-yourself)).

The server is **opt-in**. It only starts when you list `intellij` in `language_servers` and accept the JetBrains User Agreement in the settings.

## Turning it on

For all projects, in your Zed `settings.json`:

```jsonc
"languages": {
  "Java": {
    "language_servers": ["intellij", "!jdtls", "..."],
    "debuggers": ["intellij_jvm"]
  }
}
```

For one project only, put the same `languages` block into `.zed/settings.json` inside that project.

To go back to JDTLS, remove `"intellij"` and `"!jdtls"` again (or write `"!intellij"`).

## All settings

All keys are optional except `accept_eula`.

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

      // Use a locally built java-lsp-proxy instead of the downloaded one.
      "lsp_proxy_path": "/path/to/java-lsp-proxy",

      // Use your own server installation instead of the managed download.
      // It must point at the folder that contains bin/intellij-server and EULA.txt.
      "intellij_server_path": "/path/to/intellij-server-root",
      // Only needed with intellij_server_path: the first 16 hex digits of
      // the SHA-256 of its EULA.txt (shasum -a 256 EULA.txt | cut -c1-16).
      "eula_hash": "…",

      // Server settings, using the same keys as the VS Code extension.
      // Applied when the server starts (restart it after changing them):
      "intellij.buildTool": "gradle",                 // when both Maven and Gradle files exist
      "intellij.jdkForSymbolResolution": "/path/to/jdk",
      "intellij.projects": [],                        // externally configured projects
      "intellij.completion": { "caseSensitivity": "firstLetter" },
      // Read live:
      "jetbrains.java.hints.types.local variable": false
    }
  }
}
```

## License

The IntelliJ server needs an **IntelliJ IDEA Ultimate** (or All Products Pack) subscription. A 30-day trial is available and is shared with the IntelliJ IDEA desktop app. A trial unlocks all features.

The VS Code extension activates licenses with its own UI. Zed cannot show that UI, so use one of these instead:

1. **The server's `license` command** (easiest). After the server was downloaded once, run in a terminal:

   ```sh
   # macOS
   IJ=$(echo ~/Library/Application\ Support/Zed/extensions/work/java/intellij/*/server/bin/intellij-server)
   # Linux
   IJ=$(echo ~/.local/share/zed/extensions/work/java/intellij/*/server/bin/intellij-server)

   "$IJ" license status     # show the current state
   "$IJ" license login      # sign in with a JetBrains account
   "$IJ" license trial      # start an anonymous trial
   "$IJ" license activate   # activation code, key file or license server
   "$IJ" license reset      # remove the license from this machine
   ```

   On Windows the launcher is `intellij-server.exe` under `%LOCALAPPDATA%\Zed\extensions\work\java\intellij\<version>\server\bin\`.
2. **A license key file**: set `license_file`. While it is set, the server uses only this file.
3. **A floating license server** (companies): set `license_server`. If it uses a certificate from a private company CA, also set `ca_certificates`.

The server also reads the variables `INTELLIJ_SERVER_LICENSE` (the key text), `INTELLIJ_SERVER_LICENSE_FILE` and `JETBRAINS_LICENSE_SERVER` from the environment Zed was started with. The settings above win over the last two.

Then run `editor: restart language server` in Zed.

## Build tools and JDKs

The server does **not** bring its own Maven or Gradle. To import a project it runs:

- **Maven**: `mvnw` in the project if it exists, otherwise `mvn` from your `PATH`.
- **Gradle**: the Gradle wrapper of the project (`gradlew`), as usual.

Check with `mvn -v` in a terminal inside your project. The extension passes the `PATH` of your project's shell to the server, so tools from mise, direnv or SDKMAN are found too. Zed reads that shell environment once, so **quit Zed completely and open it again** after installing Maven.

The server runs on its own bundled Java runtime, so you do not need a special JDK for the server. Your project still needs a JDK for its own Java version. If the server picks the wrong one, set `intellij.jdkForSymbolResolution`.

## Library sources

Go to definition into the JDK or a dependency opens its source code. The proxy extracts the file from the source archive (`src.zip` of the JDK, `*-sources.jar` of a dependency) into a read-only cache in your temp folder (`intellij_library_sources-<uid>/`). Your OS cleans it up.

A class without sources (a dependency that has no sources jar, or a JDK without `src.zip`) opens as a stub the server generates from the class file: all declarations and signatures, but no method bodies (`/* compiled code */`). Hover, go to definition and the outline work inside the stub.

Links inside hover documentation open in Zed, except links to classes without sources, which are shown as plain text.

## Spring Boot properties files

To use the server in `.properties` files too, list it for the `Properties` language:

```jsonc
"languages": {
  "Properties": { "language_servers": ["intellij", "..."] }
}
```

In `application.properties`, `application-<profile>.properties` and the `bootstrap` equivalents you then get:

- **Completion of keys**: type `spring.data` and pick `spring.datasource.url`. Each entry shows the type and, where there is one, the default value. The list comes from the keys the server finds in your project's dependencies, so it matches your Spring Boot version and starters.
- **Go to definition on a key**: jumps to the configuration class that reads it.

The server itself answers completion in these files with an empty list. The proxy fills the gap from the server's `intellij.spring.boot.configKeys` command. Values are not completed, and `application.yml` is not supported.

That command is not documented by JetBrains, and the server updates itself, so key completion can stop working after a server update. If the list stays empty, look for a `[spring]` warning in the language server logs and [open an issue](https://github.com/NeikiDev/java/issues). Go to definition and the class stubs use standard LSP features and are not affected.

## Debugging and tests

The server has its own debugger. This extension exposes it as three debug adapters:

| Adapter | Use |
|---|---|
| `intellij_jvm` | Start a main class, or attach to a running JVM |
| `intellij_gradle` | Start through Gradle |
| `intellij_bazel` | Start through Bazel |

Set `"debuggers": ["intellij_jvm"]` for Java (see [Turning it on](#turning-it-on)). Then the **debug buttons in the gutter** next to `main` methods and tests use the IntelliJ debugger. Test buttons let the server find the test, compile the test sources and start JUnit or TestNG with the right class path. Test output shows up in the debug console.

You can also write configurations in `.zed/debug.json`:

```jsonc
[
  {
    "label": "Debug App",
    "adapter": "intellij_jvm",
    "request": "launch",
    "mainClass": "com.example.App",   // required
    "args": ["--verbose"],
    "vmArgs": ["-Xmx1g"],
    "cwd": "$ZED_WORKTREE_ROOT"        // relative paths start at the project folder
  },
  {
    "label": "Debug App via Gradle",
    "adapter": "intellij_gradle",
    "request": "launch",
    "mainClass": "com.example.App",
    "gradleArgs": ["--offline"]
  },
  {
    "label": "Attach to JVM",
    "adapter": "intellij_jvm",
    "request": "attach",
    "hostName": "localhost",
    "port": 5005                       // JDWP port, required
  }
]
```

Run buttons (without debugging) and tasks use your build tool and work the same with both servers.

## What works and what does not

Tested on macOS with Maven projects, Spring Boot 4.2 and JPA (see [`examples/`](../examples)).

**Works**

- Completion, including auto import with the package shown (`List (java.util)`). Types from `java.awt`, `com.sun`, `sun`, `jdk`, `org.graalvm` and `io.micrometer.shaded` are sorted to the end of the list, so `java.util.List` comes before `java.awt.List`. They can still be picked.
- Diagnostics and IntelliJ inspections, for example raw types and unused variables
- Quick fixes and code actions
- Hover documentation, go to definition, find references, rename, formatting, inlay hints
- Go to definition into the JDK and into dependencies, with sources where they exist and a signature stub where they do not
- Debugging of `main` methods and of single tests, including Spring Boot apps
- Spring: missing beans ("Could not autowire. No beans of 'X' type found")
- Spring Data: wrong property names in derived queries (`findByMail` → "Cannot resolve property 'mail'")
- JPQL: completion of entity fields inside `@Query`
- `application.properties`: completion of Spring Boot keys and go to definition on a key (see [Spring Boot properties files](#spring-boot-properties-files))

**Does not work (yet)**

These are limits of the JetBrains server, not of Zed or this extension:

- Spring Data: completion of query method names from entity fields (`findByEmailAndActive…`)
- Spring: no warning for unknown properties in `@Value("${...}")`
- Completion of values in `application.properties` (the server knows a key's type and default, not its allowed values)
- Completion in `application.yml`
- Method bodies of classes without sources (the server only produces signature stubs, it does not run a full decompiler)

If you miss one of these, ask JetBrains for it, since they want feedback on the extension.

## Troubleshooting

First look at the logs: run `dev: open language server logs` in Zed and choose `intellij`. The first lines also show the path of the server's own log file.

**"Cannot run program "mvn"" / completion knows nothing about your dependencies**
Maven is not installed or not on your `PATH`. Install it (`brew install maven`, `sdk install maven`, or your package manager), quit Zed completely and open it again. Or add the Maven wrapper (`mvnw`) to your project.

**"Another language server already uses the instance directory"**
A server for the same project is still running or still shutting down, often right after a restart or when the same folder is open in two Zed windows. Wait a few seconds and run `editor: restart language server`. If it keeps happening, look for old processes (`ps aux | grep intellij-server`) and stop them.

**"The IntelliJ language server is proprietary … set accept_eula"**
You listed `intellij` but did not accept the agreement yet. Read it and set `"accept_eula": true` (see [All settings](#all-settings)).

**The server starts, but nothing works / "not licensed"**
Activate a license or trial (see [License](#license)) and restart the language server.

**Go to definition into libraries or debugging does not work**
The proxy is too old. This happens if `lsp_proxy_path` points to an old build, or if a proxy was copied into the extension folder by hand (`just proxy-install`). Delete `…/extensions/work/java/bin/java-lsp-proxy` and restart Zed, or rebuild the proxy.

**No completion in `application.properties`**
The server is only used for `.properties` files if you list it for the `Properties` language too (see [Spring Boot properties files](#spring-boot-properties-files)). Listing it for `Java` is not enough. Add the block, then run `editor: restart language server`.

**The first start takes long**
The first start downloads about 390 MB and indexes the JDK and your dependencies. Later starts are much faster.

## Files on disk

| What | Where (macOS) | Size |
|---|---|---|
| Server download | `~/Library/Application Support/Zed/extensions/work/java/intellij/<version>/` | about 1.6 GB |
| Per-project server folder and logs | `~/Library/Caches/intellij-<hash>/` | small |
| Indexes | `~/Library/Caches/JetBrains/IntelliJServer/` | about 1 GB for a small Spring project, grows with projects |
| Library sources cache | `$TMPDIR/intellij_library_sources-<uid>/` | small |

On Linux the extension folder is `~/.local/share/zed/extensions/work/java/`, on Windows `%LOCALAPPDATA%\Zed\extensions\work\java\`. After an update the extension keeps the new and the previous server version and deletes older ones. To free all space, delete the folders above.
