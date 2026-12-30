<p align="center">
  <img src="assets/arro-jls.svg" width="112" alt="arro-jls logo">
</p>

<h1 align="center">arro-jls</h1>

<p align="center">
  <b>A fast, native Java language server written in Rust. No JVM.</b><br>
  Completion, navigation, diagnostics and refactoring over LSP, in tens of megabytes instead of hundreds.
</p>

<p align="center">
  <a href="https://pablosensei.github.io/arro-jls/"><b>Website</b></a> ·
  <a href="https://github.com/PabloSensei/arro-jls/releases">Releases</a> ·
  <a href="https://github.com/PabloSensei/arro">Arro, the Java IDE it is built for</a>
</p>

<p align="center">
  <a href="https://github.com/PabloSensei/arro-jls/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/PabloSensei/arro-jls?include_prereleases&label=release&color=EA580C"></a>
  <a href="https://github.com/PabloSensei/arro-jls/actions/workflows/build.yml"><img alt="Build" src="https://img.shields.io/github/actions/workflow/status/PabloSensei/arro-jls/build.yml?branch=main&label=build"></a>
  <a href="LICENSE"><img alt="License: GPL-3.0-or-later" src="https://img.shields.io/badge/license-GPL--3.0--or--later-1F1F23"></a>
  <img alt="Platform: Windows, Linux, macOS" src="https://img.shields.io/badge/platform-Windows%20%C2%B7%20Linux%20%C2%B7%20macOS-1F1F23">
  <a href="https://github.com/sponsors/PabloSensei"><img alt="Sponsor" src="https://img.shields.io/badge/sponsor-%E2%99%A5-EA580C"></a>
</p>

<p align="center">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-000000?style=for-the-badge&logo=rust&logoColor=white">
  <img alt="Java" src="https://img.shields.io/badge/Java-up%20to%2025-EA580C?style=for-the-badge&logo=openjdk&logoColor=white">
  <img alt="LSP" src="https://img.shields.io/badge/LSP-stdio-1F1F23?style=for-the-badge">
  <img alt="Maven" src="https://img.shields.io/badge/Maven-C71A36?style=for-the-badge&logo=apachemaven&logoColor=white">
  <img alt="Gradle" src="https://img.shields.io/badge/Gradle-02303A?style=for-the-badge&logo=gradle&logoColor=white">
</p>

<p align="center">
  <a href="https://github.com/PabloSensei/arro-jls/releases/latest"><b>Download</b></a> ·
  <a href="#features">Features</a> ·
  <a href="#benchmarks">Benchmarks</a> ·
  <a href="#install">Install</a> ·
  <a href="#editor-setup">Editor setup</a> ·
  <a href="#status">Status</a> ·
  <a href="https://github.com/PabloSensei/arro-jls/issues/new">Report a bug</a>
</p>

<p align="center">
  <img src=".github/readme/hero.png" alt="Arro in the Dark theme running on arro-jls: completion inside an unfinished lambda in Spring PetClinic lists the methods of Pet" width="100%">
</p>

> [!NOTE]
> **arro-jls is an early preview.** It covers everyday editing and finds most of the errors javac would, but it does not replace a build: see the [known limitations](#known-limitations). Bug reports are very welcome.

## Why arro-jls

- **No JVM.** One executable of about 9 MB. It reads `.class` files, jars and the JDK image itself, so nothing has to warm up.
- **Light.** About 50 MB of memory on a generated project of 100,000 lines, where Eclipse JDT LS takes about 890 MB.
- **Quick.** Hover, go to definition and completion usually answer within a few milliseconds, and diagnostics follow as you type.
- **Safe with code you just cloned.** It never runs a build script, a Maven or Gradle wrapper or an annotation processor, starts no other process and never goes online. Only the debugger opens a connection, to the program you debug.
- **Close to javac.** It infers generics, lambdas and overloads by the rules of the language, and its answers are [checked against javac](#checked-against-javac). A check that cannot be certain stays silent instead of marking correct code as an error.

## Features

<table>
  <tr>
    <td width="50%" valign="top">
      <h3>Completion and documentation</h3>
      Members, locals, types, keywords, imports and method stubs to override, also in the middle of an unfinished statement. Types are followed through <code>var</code>, generics, lambdas, method references and long call chains. Hover shows the signature with its Javadoc, signature help picks the matching overload, inlay hints name the parameters, and postfix templates such as <code>list.for</code> and <code>name.var</code> finish a statement.
    </td>
    <td width="50%" valign="top">
      <img src=".github/readme/hover.png" alt="Hover on a repository method shows its signature and Javadoc with parameters and return value">
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src=".github/readme/quick-fix.png" alt="Quick fixes for an unhandled FileNotFoundException: add it to the throws clause or surround the statement with try/catch">
    </td>
    <td width="50%" valign="top">
      <h3>Diagnostics with quick fixes</h3>
      Wrong types and arguments, unresolved names, missing <code>return</code>, unreachable code, variables without a value, unhandled exceptions, incomplete <code>switch</code>, broken overrides and more, with warnings for unused and deprecated code. Files that are not open are checked in the background. Quick fixes add an import, create a class, method or field, change a type or signature, add <code>throws</code> or <code>try</code>/<code>catch</code>.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <h3>Navigation</h3>
      Definition, type definition, implementations and references across the project, call and type hierarchies, document and workspace symbols, code lenses with usages and implementations. Definition also opens the JDK and libraries: their sources when these are on disk, an outline of the class when not.
    </td>
    <td width="50%" valign="top">
      <h3>Refactoring and generation</h3>
      Rename, move and change signature across files, extract a variable, constant, field, method, parameter or interface, inline variables, constants and methods. Generate constructors, accessors, delegates, <code>equals</code>, <code>hashCode</code> and <code>toString</code>, override methods, organize imports and format with the project's code style.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <h3>Projects as they are</h3>
      Reads Maven <code>pom.xml</code> with parents, BOMs and transitive dependencies, Gradle build files with version catalogs, Eclipse <code>.classpath</code>, multi-module layouts and plain folders with jars. Libraries come from the local Maven and Gradle caches.
    </td>
    <td width="50%" valign="top">
      <h3>Modern Java and Lombok</h3>
      Sources up to Java 25 with records, sealed types and pattern matching. Lombok works without running it: accessors, constructors, builders, <code>@Data</code>, <code>@Value</code>, <code>@With</code>, loggers and <code>val</code> are known to completion, navigation and diagnostics.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <h3>Debugger</h3>
      A debug adapter is built in, also without a JVM of its own: breakpoints with conditions, hit counts and log messages, exceptions, stepping, variables, expressions, returning to an earlier frame and replacing changed classes in the running program. Works with Java 8 to 25.
    </td>
    <td width="50%" valign="top">
      <h3>Fits existing integrations</h3>
      Answers the <code>java/*</code> requests and debug commands that editors know from Eclipse JDT LS and java-debug, so an existing integration needs few changes.
    </td>
  </tr>
</table>

## Checked against javac

The same code goes through javac and arro-jls, and the answers are compared.

| Project | Java files | Correct code marked as an error | Same method result type | Completion lists the member |
|---|---:|---:|---:|---:|
| [Spring PetClinic](https://github.com/spring-projects/spring-petclinic) | 50 | **0** | 97.4% | 97.7% |
| [DGS Framework](https://github.com/Netflix/dgs-framework) | 126 | **0** | 92.8% | 98.2% |
| [Apollo](https://github.com/apolloconfig/apollo) | 886 | **0** | 98.9% | 97.1% |
| [Guava](https://github.com/google/guava) | 1,618 | **0** | 98.3% | 98.3% |

- Every file was checked for errors; types and completion were compared at sampled places in each file.
- All 15,066 source files of JDK 25 also open without a single error.
- 265 refactorings on small projects were applied and compiled with javac: no errors, and the programs that run print the same as before.
- 230 debugger expressions were compared with java-debug: the values agree in all that java-debug can evaluate, except one cast that it returns as empty.
- 2,000 typical mistakes were put into the code of the four projects one at a time: a missing `return`, a swapped argument, a wrong generic type, a lambda that returns the wrong thing. arro-jls reports an error for 92% of them, on the same line as javac for 84%. They were set aside during development.
- Debugger expressions with lambdas and method references were compared with the same expressions compiled by javac, on Java 8, 17, 21 and 25: the values agree.

## Benchmarks

A generated project of 100,000 lines in 1,334 files, the same LSP client for both servers, on a Windows 11 desktop. Times are medians; each value is the slower of two runs for arro-jls and the faster one for Eclipse JDT LS.

| | arro-jls 0.3.0 | Eclipse JDT LS 1.63 |
|---|---:|---:|
| Memory after indexing and queries (working set) | **51 MB** | 890 MB |
| Peak memory | **54 MB** | 890 MB |
| Hover | **0.13 ms** | 3.2 ms |
| Go to definition | **0.09 ms** | 3.6 ms |
| Completion | **3.6 ms** | 17 ms |
| Find references | **3.4 ms** | 165 ms |
| Open a file to its diagnostics | **20 ms** | 1,747 ms |
| Edit to fresh diagnostics | **0.5 ms** | 460 ms |

The table shows the cost of a request, not equal features: Eclipse JDT LS contains a full Java compiler. The generated files are also simpler than real code. In real code it depends on the file: while typing in `Maps.java` of Guava, a file of more than 4,000 lines, completion takes about 40 ms (0.2.0: 96 ms) and up to 160 ms at worst places, with about 140 MB of memory.

## Install

Download the archive for your system from [Releases](https://github.com/PabloSensei/arro-jls/releases/latest), unpack it and put `arro-jls` on your `PATH`. Every archive has a `.sha256` file next to it.

| System | Archive |
|---|---|
| Windows x86-64 | `arro-jls-<version>-windows-x86_64.zip` |
| Linux x86-64, glibc 2.35 or newer | `arro-jls-<version>-linux-x86_64.tar.gz` |
| macOS, Apple silicon | `arro-jls-<version>-macos-aarch64.tar.gz` |
| macOS, Intel | `arro-jls-<version>-macos-x86_64.tar.gz` |

Or build it with a stable [Rust](https://rustup.rs) toolchain:

```shell
cargo install --locked --git https://github.com/PabloSensei/arro-jls
```

A JDK is not needed to run the server. When one is installed, arro-jls reads the full JDK API from it; without one it knows the most used classes of `java.lang`, `java.io` and `java.util`.

Build the project once with Maven or Gradle first: arro-jls downloads nothing and finds libraries only in the local caches.

## Editor setup

arro-jls speaks LSP over standard input and output and takes no arguments, so any LSP client can start it.

**Arro.** [Arro](https://github.com/PabloSensei/arro) 0.2.0 and newer come with arro-jls and use it for Java analysis and debugging. There is nothing to set up.

**Neovim 0.11 or newer:**

```lua
vim.lsp.config['arro_jls'] = {
  cmd = { 'arro-jls' },
  filetypes = { 'java' },
  root_markers = { { 'settings.gradle', 'settings.gradle.kts', 'mvnw', 'gradlew' }, 'pom.xml', '.git' },
}
vim.lsp.enable('arro_jls')
```

**Helix**, in `languages.toml`:

```toml
[language-server.arro-jls]
command = "arro-jls"

[[language]]
name = "java"
language-servers = ["arro-jls"]
```

### Debugging

The server starts a debug session on the command `vscode.java.startDebugSession` (`workspace/executeCommand`) and answers with a local port. A client that speaks the Debug Adapter Protocol connects to it and sends `attach` with the host and the debug port of a program started with `-agentlib:jdwp`. `vscode.java.resolveMainClass` lists the main classes of the project.

### Configuration

Settings come from `initializationOptions` or `workspace/didChangeConfiguration`. All are on by default.

| Setting | What it controls |
|---|---|
| `arro.codeLens` | Usages and implementations above declarations |
| `arro.inlayHints` | Parameter names and inferred `var` types |
| `arro.unresolvedDiagnostics` | Checks for unresolved imports, types and names |

| Environment variable | Meaning |
|---|---|
| `ARRO_JLS_JDK_HOME` | The JDK to read; otherwise `JAVA_HOME`, then the usual install folders |
| `ARRO_JLS_M2_REPO` | The local Maven repository |
| `ARRO_JLS_M2_SETTINGS` | The Maven `settings.xml` |
| `ARRO_JLS_GRADLE_CACHE` | The Gradle cache |
| `ARRO_JLS_DEBUG` | Set to log incoming methods to standard error |

## Status

| Area | State |
|---|---|
| Hover, definition, references, symbols, hierarchies | ✅ Works |
| Completion, signature help, inlay hints, also in unfinished code | ✅ Works |
| Rename, move, change signature, extract, inline, generate | ✅ Works |
| Formatting and organize imports | ✅ Works |
| Debugger | ✅ Works, attaches to a running program |
| Diagnostics and quick fixes | ✅ Most errors javac reports, see [the comparison](#checked-against-javac) |
| Lombok | ✅ The common annotations, built in |
| Maven and Gradle projects | 🚧 Read without running the build tool |
| Other annotation processors | 🗓️ Not run |

### Known limitations

- **Not a compiler.** Some errors are missed, so no errors from arro-jls does not mean that the project compiles. Keep running your build.
- **Gradle scripts are read as text.** Dependencies computed by build logic or added by plugins are not seen.
- **Kotlin, Groovy and Scala** classes of the project are known by name. Their members are known once the project is built.
- **Generated code** is seen only when its sources lie in a source folder of the project. Lombok is the exception.
- **Debugger expressions** can contain lambdas and method references, but no anonymous or local classes and no `synchronized` inside them.
- **Formatting** follows indentation, margins and import order of the project, not every option of other formatters.
- **Most quick fixes** change only the open file.

## Build from source

```shell
cargo build --release
cargo test
```

The binary lands in `target/release`. The code is plain Rust with four direct dependencies and no C or C++ libraries.

| Path | What |
|---|---|
| `src/server.rs` | LSP requests and the state of open documents |
| `src/model.rs`, `src/semantic.rs` | Types, scopes and members of a file and of the project |
| `src/project.rs` | Source folders, Maven, Gradle and the JDK |
| `src/classfile.rs`, `src/archive.rs`, `src/jimage.rs` | Readers for class files, jars and the JDK image |
| `src/types.rs`, `src/typeenv.rs`, `src/typeinfer.rs` | Java types, inference and overload resolution |
| `src/typeinfer/diagnostics.rs`, `src/definite.rs`, `src/unresolved.rs` | Compiler checks, definite assignment, unresolved names |
| `src/resilient.rs` | Reading files with syntax errors |
| `src/refactor/` | Refactorings, generated code and class outlines |
| `src/formatter.rs`, `src/postfix.rs`, `src/inspections.rs` | Formatting, postfix templates, warnings |
| `src/debug/` | The debug adapter and the connection to the JVM |
| `src/foreign.rs` | Names declared in Kotlin, Groovy and Scala sources |
| `src/lombok.rs` | Members that Lombok would generate |
| `tests/` | Tests that talk to the server over LSP |

## Support

arro-jls is free. If it saves you time, you can support its development through [GitHub Sponsors](https://github.com/sponsors/PabloSensei).

Found a problem? [Open an issue](https://github.com/PabloSensei/arro-jls/issues/new). A small Java file that shows it helps the most.

## Acknowledgements

arro-jls stands on [java-lang](https://crates.io/crates/java-lang) for the Java syntax tree, [flate2](https://github.com/rust-lang/flate2-rs) for reading jars and [Serde](https://serde.rs) for JSON. The pictures show [Spring PetClinic](https://github.com/spring-projects/spring-petclinic).

## License

arro-jls is free software, licensed under the [GNU General Public License, version 3 or later](LICENSE) (GPL-3.0-or-later). An editor that starts it as a separate process may use any license.

Java is a trademark of Oracle. arro-jls is not affiliated with Oracle or the Eclipse Foundation.
