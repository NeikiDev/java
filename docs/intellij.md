# IntelliJ language server: full reference

This page explains everything about the IntelliJ mode in detail. For a quick setup, see the [README](../README.md).

- [How it works](#how-it-works)
- [Turning it on](#turning-it-on)
- [All settings](#all-settings)
- [License](#license)
- [Build tools and JDKs](#build-tools-and-jdks)
- [Library sources](#library-sources)
- [Snippets and new files](#snippets-and-new-files)
- [Parameter names in completion](#parameter-names-in-completion)
- [Semicolons after void methods](#semicolons-after-void-methods)
- [Generating code](#generating-code)
- [Refactorings that ask questions](#refactorings-that-ask-questions)
- [Lombok](#lombok)
- [Javadoc](#javadoc)
- [TODO comments](#todo-comments)
- [Spring Boot properties files](#spring-boot-properties-files)
- [Spring Data query methods](#spring-data-query-methods)
- [Maven pom.xml files](#maven-pomxml-files)
- [Reloading the project](#reloading-the-project)
- [Debugging and tests](#debugging-and-tests)
- [What works and what does not](#what-works-and-what-does-not)
- [Resource use](#resource-use)
- [Troubleshooting](#troubleshooting)
- [Files on disk](#files-on-disk)

## How it works

```
Zed  ──LSP──>  intellij-lsp-proxy  ──LSP──>  intellij-server
                  │
                  ├─ turns jar: library links into real files Zed can open
                  ├─ rewrites IntelliJ hover links into links Zed can follow
                  ├─ completes Spring Boot keys, Spring Data method names,
                  │  Maven dependencies, new-file templates and
                  │  Javadoc comments itself
                  ├─ adds code actions that generate getters, setters,
                  │  constructors, equals() and hashCode(), that add
                  │  missing methods, and that go to a class's tests
                  │  and back
                  ├─ adds TODO comments to the diagnostics
                  ├─ asks the questions of refactorings (which import,
                  │  which options, go on despite conflicts?) as
                  │  notifications
                  └─ relays the debugger and fixes its source paths
```

- **intellij-server** is the engine behind JetBrains' "Java and Kotlin by IntelliJ IDEA" extension for VS Code. The extension downloads it directly from `download.jetbrains.com` (about 390 MB, about 1.6 GB unpacked). The version is the one pinned by the latest JetBrains extension on [Open VSX](https://open-vsx.org/extension/JetBrains/intellij-server). The download is checked before it is used, see [Download check](#download-check).
- **intellij-lsp-proxy** is a small native program from this repository. It is downloaded from this repository's GitHub releases, or you build it yourself (see [Building the proxy](../README.md#building-the-proxy-yourself)). JDTLS has its own proxy, `java-lsp-proxy`; both share their base in `crates/proxy-common`.

The server is **opt-in**. It only starts when you list `intellij` in `language_servers` and accept the JetBrains User Agreement in the settings.

### Download check

JetBrains publishes the SHA-256 of every server archive next to it on `download.jetbrains.com`, as `<archive>.sha256`. The extension installs a new server version like this:

1. It reads the `.sha256` file over HTTPS, without following redirects, so the hash always comes from `download.jetbrains.com` itself. If it is missing or not in the expected format (`<hash> *<archive name>`), nothing is downloaded.
2. It downloads the archive as one file (about 390 MB).
3. It computes the archive's SHA-256 and compares it with the published one. If they differ, the archive is deleted, nothing is unpacked and this version is not started. The error says "did not match its expected checksum". The same version is then not downloaded again for an hour, unless JetBrains publishes a new checksum for it.
4. Only then it unpacks the archive (zip on macOS and Windows, `.tar.gz` on Linux), from the same open file it checked. This runs inside the extension, because Zed's own unpacking happens during the download, before the extension could check anything. Entries that would land outside the install folder stop the install. The few symbolic links in the archive (license notices inside the bundled Java runtime) become copies of the files they point to.

The status bar shows "Downloading" for all four steps. Unpacking takes longer than before, see [The first start takes long](#troubleshooting).

What the check covers: the `.sha256` file comes from the same host as the archive, and that host passes the archive download on to a content delivery network. So the check catches a download that broke or a copy that was swapped on the way. It does not help if `download.jetbrains.com` itself serves a bad archive together with a matching checksum.

An install that was cut off, for example because Zed quit during the download, can leave a hidden archive file or staging folder in the `intellij` folder. The next install deletes the ones that are older than a day.

What is not checked:

- **Servers installed before this check existed** are kept and still used. Their archive is gone, so they cannot be checked afterwards. The next server version JetBrains publishes is downloaded and checked. To check now, delete the `intellij` folder in the extension's work folder (see [Files on disk](#files-on-disk)) and restart the language server.
- **A server you point to with `intellij_server_path`** is used as it is.
- When an update fails its check and an older server version is still installed, the extension starts the older one, as it does for any failed update. The error is then only in Zed's log (`zed: open log`).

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

The list of all `lsp.intellij.settings` keys, with examples, is in the [README](../README.md#settings).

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

Check with `mvn -v` in a terminal inside your project. Zed starts the server with the environment of your project's shell, so tools from mise, direnv or SDKMAN are found too. Zed reads that environment once, so **quit Zed completely and open it again** after installing Maven.

The server runs on its own bundled Java runtime, so you do not need a special JDK for the server. Your project still needs a JDK for its own Java version. If the server picks the wrong one, set `intellij.jdkForSymbolResolution`.

For **Bazel** projects the server has two settings of its own, sent at start like in JetBrains' VS Code extension (`bazelSettings` in the initialization options):

- `intellij.bazel.projectview`: the `.bazelproject` file to import with. A relative path starts at the project folder, an absolute one is used as it is, and a leading `~` is your home folder. Without it the server picks one itself. A `project-path` in an `intellij.projects` entry wins over it.
- `intellij.bazel.build`: `false` runs only loading and analysis (`bazel build --nobuild`) during the import. Default: `true`.

They are not part of a debug configuration: the `intellij_bazel` debug adapter takes the target and Bazel options in its own fields.

### Settings changes while the server runs

The server reads `intellij.buildTool`, `intellij.jdkForSymbolResolution`, `intellij.projects`, `intellij.completion`, `intellij.forkFromWorkspace` and the `intellij.bazel.*` settings once, when it starts. Zed does not restart the server when `lsp.intellij.settings` change; it sends the new workspace configuration instead. The proxy compares the options in it with the ones of the start or of the last reload and, when they differ, acts on `intellij.workspace.reloadOnBuildFileSave`:

- `"always"` (default): it asks the server to reload the project with the new options (`intellij/reloadWorkspace`, the request JetBrains' VS Code extension sends). The import shows up in the status bar as usual, and "Project reloaded." is shown at the end. If the reload fails, Zed shows the server's message; the same settings are then not tried again by themselves, use [Reload project](#reloading-the-project) or change the setting again.
- `"prompt"`: Zed asks once per change "The IntelliJ settings that are read at server start changed. Reload the project to apply them?" with a **Reload project** button.
- `"never"`: nothing happens until you reload the project yourself or restart the server.

Whatever the mode, every later reload uses the settings as they are then. When settings change while a reload runs, one more reload follows it. Changes to other settings (a theme, a key binding) send the same configuration again and do not reload anything. A change of `intellij.completion` alone does not reload either: it is sent with the next reload, but JetBrains says it needs a restart.

The setting's name comes from JetBrains' extension. There it reacts to saving `.vscode/settings.json`, not to saving a build file, and that extension has no code for saved build files at all. So the server probably notices a changed `pom.xml` or `build.gradle` itself; this was not tried. The proxy asks after a saved `pom.xml` (see [Reloading the project](#reloading-the-project)) and drops the question's reload when an import has started in the meantime.

## Library sources

Go to definition into the JDK or a dependency opens its source code. The proxy extracts the file from the source archive (`src.zip` of the JDK, `*-sources.jar` of a dependency) into a read-only cache in your temp folder (`intellij_library_sources-<uid>/`). Your OS cleans it up.

A class without sources (a dependency that has no sources jar, or a JDK without `src.zip`) opens as a stub the server generates from the class file: all declarations and signatures, but no method bodies (`/* compiled code */`). Hover, go to definition and the outline work inside the stub.

Links inside hover documentation open in Zed, except links to classes without sources, which are shown as plain text.

## Snippets and new files

**In code** the server brings IntelliJ's live templates. They show up in completion like any other suggestion:

| Type | Where | You get |
|---|---|---|
| `sout`, `soutv`, `soutm` | in a method | `System.out.println(...)`, with a variable or the method name |
| `fori`, `iter` | in a method | a counting loop, a for-each loop |
| `ifn` | in a method | `if (x == null) { }` |
| `psvm` or `main` | in a class | `public static void main(String[] args) { }` |
| `pub` | in a class | getters, `equals`, `hashCode`, `toString` |

**In a new file**, type the kind of type you want: `class`, `interface`, `record`, `enum`, `@interface` or `exception`. The suggestion marked "New class" (or "New record", and so on) inserts the whole declaration, with the package of the folder and the name of the file:

```java
package dev.example.shop.order;

public class Invoice {
    
}
```

This works as long as the file has no type yet. A license comment, a `package` statement and imports may already be there; an existing `package` statement is not repeated. A file outside the project's source folders gets the declaration without a package.

The server only completes the keyword here. The proxy asks it to fill in a file template (the `interpolateFileTemplate` command the VS Code extension uses when a file is created) and offers the result as a snippet. The templates are the defaults of the VS Code extension and cannot be changed yet.

## Parameter names in completion

Pick a method from the completion list and its parameter names are put between the parentheses, as JDTLS does it:

```java
customers.findByNameAndEmail(name, email)
//                           ^^^^  ^^^^^ placeholders
```

- The first name is selected. Type to replace it, or press `tab` to keep it and go to the next one. After the last one, `tab` puts the cursor behind the closing parenthesis.
- This works for methods and constructors (`new Customer(name, email)`).
- An overloaded constructor (`Car(int age)` and `Car(String name)`) gets empty parentheses: the server lists it once, without parameter names. It is shown as `Car dev.example(…)`, next to the plain type `Car dev.example`.
- Methods without parameters get empty parentheses as before.
- Nothing changes where the server does not insert empty parentheses: a method reference (`Customer::getName`) or an overriding method with its body.
- If the call already has its parentheses, only the name is replaced. Rename `getVorname()` to `getNa`, pick `getName` and you get `getName()`, not `getName()()`. This works with `"guess_method_arguments": "off"` too.
- When the server does not know the names (a library without sources or debug information shows `(String, int)`), the parentheses stay empty.

The server inserts empty parentheses, but each method in its completion list carries the parameter names (`(String name, String email)`, shown next to the method in the list). The proxy turns the inserted text into a snippet with these names, in the list and again when Zed asks for an item's details (`completionItem/resolve`). If the server's answer to that request lacks the parameter names or the text, the proxy takes them from the item Zed asked about, so the placeholders are not lost when Zed replaces the item with the answer. Constructors with type arguments work too: `new ArrayList<>(initialCapacity)`.

The server inserts its parentheses even when a `(` already follows the word at the cursor, and Zed replaces only the word, so the old parentheses stayed. JDTLS leaves the parentheses out in that case. The proxy does the same: it looks at its copy of the file, and when a `(` follows the word at the cursor, it takes the empty parentheses off the methods and constructors in the answer, before the parameter names would be added. Their ranges end at the `(`, so Zed does not replace the parentheses in the file either. Zed's resolve request carries the shortened text, and the server answers with parentheses again, so the proxy keeps the shortened text there too.

To get empty parentheses back, set `"guess_method_arguments": "off"` in `lsp.intellij.settings` and restart the language server. JDTLS's third choice, `insertBestGuessedArguments` (local variables of a matching type instead of the names), is not offered: the proxy does not know which variables are in scope.

## Semicolons after void methods

Pick a `void` method at the end of a statement and a `;` comes after it, as JDTLS does it:

```java
termin.setStart(start);
//                    ^ added
```

After the last placeholder, `tab` puts the cursor behind the `;`.

- Only methods that return `void`. A method that returns something gets no `;`: you may still want to call something on the result, and in `if (dto.isDto())` it would be wrong. The return type is the one shown next to the method in the completion list.
- Only at the end of a statement: nothing but spaces, a `//` comment or a `}` may follow the word at the cursor on its line. If a `;`, `(` or any other code follows, nothing is added.
- Not inside parentheses: not in a condition, an argument, a lambda passed as an argument (`list.forEach(t -> t.clear())`) or a `for` header. A lambda with a block body (`t -> { t.clear(); }`) and a `case A -> run();` get one.
- Not for constructors (`new Customer()` is usually assigned or passed on).

JDTLS adds the `;` to every `void` method and does not look at what is around it, so it also adds one inside a lambda that is passed as an argument. The IntelliJ server adds none. The proxy looks at its copy of the file when Zed asks for completion, and when the word at the cursor ends a statement, it adds the `;` to the `void` methods in the answer, after the parameter names. Zed's resolve request carries the text with the `;`, and the server answers without it, so the proxy adds it there again.

## Generating code

Open the code actions menu (`cmd-.` on macOS, `ctrl-.` on Linux and Windows) anywhere in a class or enum:

| Action | What it adds |
|---|---|
| Generate getters and setters | A getter and a setter for every field that lacks one. Also offered as "Generate getters" and "Generate setters" alone |
| Generate getter and setter for 'name' | The same for one field, when the cursor is on its declaration |
| Generate constructor | A constructor that sets the fields |
| Generate constructor for final fields | A constructor for the `final` fields only, as Spring's constructor injection wants. Offered when the class also has other fields |
| Generate constructor without parameters | An empty constructor next to the others, as JPA needs. `protected` in an entity. Offered when the class has a constructor and no `final` field that needs a value |
| Generate equals() and hashCode() | Both methods over the fields, with `java.util.Objects` |
| Generate builder | `builder()`, a static nested `Builder` with one method per field and `build()`, and a private constructor that takes the builder: `Customer.builder().name("Ada").build()` |
| Generate toString() | From the server itself |
| Add unimplemented methods | The methods an interface or abstract class still needs, see [Add unimplemented methods](#add-unimplemented-methods) |

The new members are added at the end of the class the cursor is in, indented like the rest of the file. An action is only offered when it has something to add:

- Methods that already exist are not generated again. An existing constructor with the same parameter types, or an existing `equals()` or `hashCode()`, hides the action.
- Static fields are left out everywhere. A `final` field gets no setter, and a `final` field with an initializer is not a constructor parameter.
- A `boolean` field gets `isActive()`. A field named `isDone` of type `boolean` or `Boolean` becomes the property `done` (`setDone`).
- `equals()` compares primitives with `==`, `float` and `double` with `compare`, arrays with `Arrays.equals`, everything else with `Objects.equals`. Missing imports are added.
- Enums get getters and a constructor, interfaces and records get nothing.
- No builder for enums, abstract or generic classes, or a class that has a `Builder` or `builder()` already. In a class without constructors the builder action also writes out the empty constructor Java would have added, so `new Customer()` keeps working. A field with an initializer (`private List<String> tags = new ArrayList<>();`) keeps that value unless the builder is given one: the builder notes in a `tagsSet` field whether `tags(...)` was called. No builder either where it would take away the constructor `@Data` or `@Value` writes for the final fields; use Lombok's `@Builder` there.
- JPA entities (`@Entity`, `@MappedSuperclass`) get no "Generate equals() and hashCode()". Comparing all fields is wrong for them: the id changes when the object is saved, reading a lazy collection loads it, and Hibernate may hand out a proxy of another class. Write these two by hand, for example comparing only the id.
- What Lombok writes is not generated again, see [Lombok](#lombok).

The server offers only "Generate toString()". For the rest the proxy asks the server for the class's fields, methods and constructors and writes the members itself. They always cover all fields; there is no dialog to pick some of them. When the editor asks for one kind of action only (for example `source.organizeImports` on save), the generated ones are not added.

### Add unimplemented methods

A class that implements an interface (or extends an abstract class) but lacks some of its methods gets an error: "Class 'OrderServiceImpl' must either be declared abstract or implement abstract method ...". Open the code actions menu on that error and pick **Add unimplemented methods**. It adds all missing methods at once at the end of the class:

```java
@Override
public List<Order> findByCustomer(String firstName, String lastName) {
    // TODO Auto-generated method stub
    throw new UnsupportedOperationException("Unimplemented method 'findByCustomer'");
}
```

- The signatures are written by the server, as IntelliJ IDEA writes them: `@Override`, the parameter names of the interface, generic types filled in (`implements Comparator<Order>` gives `compare(Order o1, Order o2)`), and the imports they need.
- The body is the one JDTLS writes: a `TODO` (shown as a diagnostic, see [TODO comments](#todo-comments)) and an exception that names the method. A method you forget fails when it is called, instead of quietly returning `0`, `""` or `null` as the server's own body (`return 0;`) would.
- Also for anonymous classes (`new Runnable() { }`) and enum constants with a body.
- The action is only offered on the error, as in JDTLS. There is no dialog to pick some of the methods: it always adds all of them.
- How it works: IntelliJ IDEA's own fix opens a dialog, so the server leaves it out. Its completion in a class body offers every method the class may implement or override (`public void run() {...}`). The proxy asks for that completion at the end of the class, without changing the file, and keeps the items that implement a method: they have `@Override` and do not call `super`, which an overriding method does. Methods that only override one with a body (`toString()`, `equals()`) are not added.
- Turning off "Insert @Override annotation" in IntelliJ's code style hides the action, since the methods can no longer be told apart.
- The completion items are resolved 8 at a time, and for at most 6 seconds in all, so a class that extends a large class (hundreds of methods to override) does not flood the server. If some items could not be resolved in time, the action holds the methods found so far, and the next request asks the server again.

## Go to test

Open the code actions menu (`cmd-.` on macOS, `ctrl-.` on Linux and Windows) anywhere in a class:

| Action | Opens |
|---|---|
| Go to test CustomerServiceTest | A test of the class. There is one action for each test the server finds |
| Go to tested class CustomerService | In a test: the class it tests |

- The server finds them the way IntelliJ IDEA's "Go to Test" does, mostly by the class names.
- A class without tests gets no action, and neither does a test whose tested class is not found.
- The tests of the outermost class are looked up, also when the cursor is in a nested class. With the cursor above the class (on an import), the file's first class is used.
- Zed has no "Go to test" command for extensions, so the proxy offers this in the code actions menu. It asks the server (`intellij/relatedTests`) and opens the file with `window/showDocument`.
- The answer is kept for 10 seconds, also while you type, so a test you just created can take that long to show up.
- When the editor asks for one kind of action only (for example `source.organizeImports` on save), these actions are not added.

## Refactorings that ask questions

Some of IntelliJ's refactorings and quick fixes need an answer before they change the code: which class to import when several have the same name, the options of Extract method or Change signature, or whether to go on when the change causes conflicts. Zed has no dialogs for language servers, so the proxy asks with Zed's notifications, one button per answer.

| The server asks | You see | Your answer |
|---|---|---|
| Pick one action (`intellij/chooseAction`), for example which `List` to import | A notification with the server's title and one button per choice | Click one. Closing the notification does nothing |
| Go on despite conflicts (`intellij/showConflicts`) | A warning with one line per conflict (`Cart.java:12: ...`) and the server's Continue and Cancel buttons | Continue makes the change. Cancel, or closing the notification, leaves the code as it is |
| Fill in options (`intellij/editOptions`), for example for Extract method | A notification that lists the options with their values, and the buttons OK (the server's label), Change options and Cancel | See below |

Options:

- OK makes the change with the values shown.
- Change options asks for each checkbox (Yes or No) and each dropdown (one button per choice) in turn, then lists the options again. Options under a checkbox that is off are skipped, as in IntelliJ IDEA's dialog.
- Text fields, numbers, lists, tables and selections keep the server's values, since a notification has no text field. This includes the name of a new method and the parameters of Extract method. Rename afterwards with `F2`.
- When the server rejects a value, it asks again and the notification lists the problem. If the problem is in a text field, only Cancel helps.
- Cancel, or closing any of these notifications, cancels the refactoring. So does a question that gets no answer within ten minutes.

Limits:

- Built from the messages of JetBrains' VS Code extension (version 1.0.162). Not tested against the server from Zed yet. If quick fixes or refactorings stop working, set `"interactive_refactorings": false` in `lsp.intellij.settings` and restart the language server.
- Zed waits for a code action it started at most `global_lsp_settings.request_timeout` seconds (default 120). Answer the questions of that action within this time.
- After Extract method, IntelliJ IDEA starts renaming the new method, and some fixes copy text to the clipboard. The server asks the editor for that with `intellij/runEditorCommand` and `intellij/copyToClipboard`. A language server cannot do either in Zed, so the proxy does not announce them.
- JetBrains' extension closes the conflicts question as soon as a file is edited. The proxy does not watch for that. The server compares the files again after your answer and stops the change if they changed.
- When the server gives up a question itself, the notification stays until you close it. Its buttons then do nothing.
- A notification shows at most 12 buttons, 20 conflicts and 30 options, and says how many it left out. A choice past the twelfth cannot be picked. Long names are cut. Two choices with the same name get a number (`List`, `List (2)`), in the server's order.
- The names in a question are the server's and come from your project. They are shown as plain text: characters that Markdown would read as formatting or as a link are escaped.

How it works:

- The server sends these questions only to an editor that announces them. The proxy adds `actionChooser`, `conflictView` and `editOptions` to the experimental client capabilities of the `initialize` request, as JetBrains' extension does.
- The extension also sets `lazyIntentions: true` in the initialization options, unless your `initialization_options` set it. With it, the server offers a code action without carrying it out, and carries it out when you choose it in the code actions menu (Zed runs the action's command with `workspace/executeCommand`). Only then can the action ask something. A [project reload](#reloading-the-project) sends the same option again.
- Each question is a `window/showMessageRequest`. The proxy waits for the button you click and sends the server the answer it expects. For a chosen action, the proxy runs its command itself.
- `"interactive_refactorings": false` turns all of this off. The server then gets Zed's capabilities unchanged and no `lazyIntentions`, as before this feature. It is read when the language server starts, so restart it after a change.

## Lombok

Lombok is understood by the IntelliJ server, not by this extension: IntelliJ IDEA reads Lombok's annotations with its bundled Lombok plugin, so there is no `-javaagent` and no `lombok_support` setting as with JDTLS. Tested from Zed with [`examples/lombok`](../examples/lombok): completion, diagnostics and go to definition know the generated members (getters, setters, builders, `@With`, the `@Slf4j` logger with its name from `lombok.config`), and debugging works. Your project needs Lombok as a normal dependency (`provided` scope in Maven, `compileOnly` and `annotationProcessor` in Gradle). Since JDK 23, `javac` runs only the annotation processors that are listed, so also add Lombok to `annotationProcessorPaths` of the `maven-compiler-plugin`, as in [`examples/lombok`](../examples/lombok/pom.xml).

The proxy's own code actions (see [Generating code](#generating-code)) know the common Lombok annotations and do not offer what Lombok already writes:

| Annotation | Not offered |
|---|---|
| `@Data` | getters, setters, constructor for final fields, `equals()` and `hashCode()` |
| `@Value` | getters, setters (all fields are final), constructor, `equals()` and `hashCode()` |
| `@Getter`, `@Setter` on the class | getters or setters for all fields |
| `@Getter`, `@Setter` on a field | getter or setter for that field, also with `AccessLevel.NONE` |
| `@AllArgsConstructor` | constructor |
| `@RequiredArgsConstructor` | constructor for final fields |
| `@NoArgsConstructor` | constructor without parameters |
| `@Builder`, `@SuperBuilder` | builder |
| `@EqualsAndHashCode` | `equals()` and `hashCode()` |

An annotation counts as Lombok's when it is written as `@lombok.Data` or when the file imports `lombok.Data` or `lombok.*`. "Generate constructor" is still offered with `@Data`, because `@Data` only writes a constructor for the final fields. Keep in mind that `@Data` writes none at all once the class has a constructor of its own. Other accessor names (`@Accessors(fluent = true)` or `lombok.accessors.*` in `lombok.config`) are not taken into account.

Everything else about the generated members comes from the server. The checklist in [`examples/lombok/TESTING.md`](../examples/lombok/TESTING.md) lists what to try, including rename; please report what does not work.

## Javadoc

Type `/**` on the line above a method, a constructor, a class or a field. The suggestion `/** */ Javadoc` appears at once; press `enter` to take it:

```java
/**
 * 
 *
 * @param name
 * @param limit
 * @return
 * @throws IOException
 */
public List<String> find(String name, int limit) throws IOException {
```

The cursor starts in the summary line. `tab` moves on to the description of each tag. You get:

- `@param` for each parameter, and `@param <T>` for each type parameter
- `@return` unless the method returns `void` or is a constructor
- `@throws` for each exception in the `throws` clause
- `@param` for each component of a record and each type parameter of a generic class
- an empty comment for a field, an enum constant or a type without type parameters

Annotations (`@Override`, `@Query(...)`, `@NonNull` on a parameter) are skipped. The suggestion only appears when the line holds nothing but `/**` (Zed's closing ` */` behind the cursor is fine), not in a comment that already has text. Press `escape` to keep a plain comment. In files indented with tabs the comment's lines may not line up yet; this is untested.

The server offers this only as the "Add Javadoc" code action, so the proxy reads the declaration below the comment and builds the snippet itself, the way JDTLS does. For the suggestion to appear as you type, the proxy adds `*` to the characters that start completion. After any other `*`, such as a multiplication, the proxy answers that there is nothing to complete, without asking the server.

## TODO comments

JDTLS shows `TODO`, `FIXME` and `XXX` comments as diagnostics. The IntelliJ server does not, so the proxy adds them to the server's diagnostics:

```java
// TODO: handle the empty list     ← blue underline, listed in the diagnostics panel
/* FIXME later */                  ← also in block and Javadoc comments
String s = "// TODO";              ← not in strings or text blocks
```

- Each tag is an information diagnostic from the source `todo`. Its message is the text from the tag to the end of the line, or to the next tag on the same line.
- Open the list with `diagnostics: deploy` (`cmd-shift-m` on macOS, `ctrl-shift-m` on Linux and Windows).
- Tags are whole words and case-sensitive: `TODO:` and `(TODO)` count, `TODOS`, `MY_TODO` and `todo` do not.
- Only open files get them, since the proxy only knows the text of open files.
- At most 1000 per file.
- If JDTLS runs for the same files too, every tag shows up twice, since JDTLS reports them itself.

Choose the tags with `todo_tags`. `[]` turns the feature off:

```jsonc
"lsp": {
  "intellij": {
    "settings": {
      "todo_tags": ["TODO", "FIXME", "HACK", "@todo"]
    }
  }
}
```

Then run `editor: restart language server`.

**Colors in the editor.** Diagnostics only underline the text. For colored `TODO` words in comments, install the **Comment** extension from Zed's extension store. This extension already passes Java comments to it, so that works with both servers.

**Cost.** Nothing happens while you type. A file is scanned only when Zed asks for its diagnostics, at most once per version, in one pass over its text (an 800 KB file takes about 1 ms).

## Spring Boot properties files

To use the server in `.properties` and `.yml` files too, list it for the `Properties` and `YAML` languages:

```jsonc
"languages": {
  "Properties": { "language_servers": ["intellij", "..."] },
  "YAML": { "language_servers": ["intellij", "..."] }
}
```

The `"..."` keeps Zed's own YAML language server. In `application.properties`, `application.yml` (or `.yaml`), their `-<profile>` variants and the `bootstrap` equivalents you then get:

- **Completion of keys**: type `spring.data` and pick `spring.datasource.url`. Each entry shows the type and, where there is one, the default value. The list comes from the keys the server finds in your project's dependencies, so it matches your Spring Boot version and starters.
- **Go to definition on a key** (properties files): jumps to the configuration class that reads it.

In YAML the keys above the cursor count. Under

```yaml
spring:
  datasource:
    ur
```

`url` is offered, and `hikari.maximum-pool-size` is inserted as one dotted key, which Spring Boot reads like the nested form. Text from the middle of a key works too: `pool` under `datasource:` finds `hikari.maximum-pool-size`. A key at the end of a line gets its `: ` added. Inside a list (`- item`) and in multi-line values (`key: |`) nothing is offered.

The server itself answers completion in these files with an empty list. The proxy fills the gap from the server's `intellij.spring.boot.configKeys` command. Values are not completed.

That command is not documented by JetBrains, and the server updates itself, so key completion can stop working after a server update. If the list stays empty, look for a `[spring]` warning in the language server logs and [open an issue](https://github.com/NeikiDev/java/issues). Go to definition and the class stubs use standard LSP features and are not affected.

## Spring Data query methods

In an interface that extends a Spring Data repository (`JpaRepository<Customer, Long>`, `CrudRepository<...>` or any other type whose name ends with `Repository`), the names of derived query methods are completed step by step:

- Type `find`, `count`, `exi` or `del` to get the beginnings: `findBy`, `findFirstBy`, `countBy`, `existsBy`, `deleteBy` and so on.
- After `By` the fields of the entity are offered with their types: `findByEmail`, `findByActive`.
- After a field you get the keywords that fit its type (`Containing` and `IgnoreCase` for a `String`, `True` and `False` for a `boolean`, `LessThan` and `Between` for numbers and dates), then `And`, `Or` and `OrderBy`.
- After `OrderBy` the fields again, then `Asc` or `Desc`.

Each suggestion is the whole name so far plus one step, so you can keep accepting suggestions until the name is complete. If you start a line with the name and no return type, the suggestion adds one: `List<Customer>` for `find`, `Optional<Customer>` for `findFirst`, `long` for `count`, `boolean` for `exists`, `void` for `delete`. A missing import of `List` or `Optional` is added too.

The server does not offer these names. The proxy asks it for the entity's fields and puts its own suggestions in front of the server's.

Not covered: the parameters of the method (write them yourself), fields inherited from a superclass of the entity, and nested properties such as `findByAddressCity`. Methods with an annotation that has arguments, like `@Query(...)`, get no suggestions.

## Maven pom.xml files

The server imports Maven projects, but it answers every request inside a `pom.xml` with an empty result. The proxy fills in the two things an XML schema cannot know.

Zed has no built-in XML language. Install the **XML** extension from Zed's extension store first, then list the server for the `XML` language:

```jsonc
"languages": {
  "XML": { "language_servers": ["intellij", "..."] }
}
```

The `"..."` keeps the XML extension's own language server, which completes element names and validates the file. In a file named `pom.xml` you then also get:

- **Completion of dependencies**: inside a `<dependency>`, `<plugin>`, `<parent>` or any other block with coordinates, `groupId`, `artifactId` and `version` are completed. Type `org.spr` in a `groupId` to see the groups, then the artifacts of that group, then its versions with the newest first. A `<plugin>` without a `groupId` uses `org.apache.maven.plugins`, like Maven does.
- **Completion of properties**: type `${` to get the properties from the file's `<properties>` block with their values, plus Maven's built-in ones such as `project.version`.

The dependencies come from your **local Maven repository** (`~/.m2/repository`, or `<localRepository>` from `~/.m2/settings.xml`). Nothing is looked up on the network, so only artifacts that were downloaded before are offered, by this or any other project. To use a new one, write its coordinates by hand once and let Maven download it.

Properties inherited from a parent POM (for example the version properties of `spring-boot-starter-parent`) are not offered.

## Reloading the project

The server imports the project with Maven or Gradle when it starts. After you change `pom.xml` or `build.gradle` (a dependency, a plugin, the Java version), it has to import it again. **Reload project** does that without restarting the language server. You find it:

| Where | When |
|---|---|
| Code actions menu (`cmd-.` on macOS, `ctrl-.` on Linux and Windows) in `pom.xml` | Always. Needs the server listed for `XML`, see [Maven pom.xml files](#maven-pomxml-files) |
| Code actions menu on the `package` line of a Java file | Always. This is the place to use after a change to a Gradle file |
| Code actions menu anywhere in a Java file | After a build file was changed in Zed, and after an import failed, until the next import starts |
| Message "pom.xml changed. Reload the project to apply the change?" | When you save a `pom.xml` you changed. **Don't ask again** stops the question until the language server restarts. If an import starts before you answer, the server has read the saved file already and the button does nothing |
| Button on the message about a failed import | Fix the build file, then press it |

The import shows its progress in the status bar, as on start. When the server is done, "Project reloaded." is shown, or "Reloading the project failed" with the server's reason. If the import itself failed, only the message about the failed import is shown.

- Zed does not send Gradle files (`build.gradle`, `build.gradle.kts`, `settings.gradle`) to the IntelliJ server: it only runs for Java, XML, properties and YAML files. So the proxy does not see a Gradle file change, and the code actions menu of a Gradle file has no reload. Use the `package` line of any Java file.
- The reload uses the settings as they are now, see [Settings changes while the server runs](#settings-changes-while-the-server-runs). `intellij.completion` and the settings outside "Project and editor" still need a restart of the language server.

**Import errors.** When the import fails, the message shows the first error lines of the build output as a code block, not only "import failed". When several folders fail in one import, the message is shown for the first one; the others are in the log. Errors that name a line of a build file are also shown as diagnostics (source `Maven`, `Gradle` or `import`) on that line, in the editor and in the diagnostics panel (`cmd-shift-m`). They go away when the next import starts. Only build files (`.xml`, `.gradle`, `.gradle.kts`) inside a folder of the project get diagnostics: the paths come from the build output, so a path outside the project, such as a parent POM elsewhere, is left out. The proxy recognizes:

- Maven problems in a POM: `'dependencies.dependency.version' for g:a:jar is missing. @ line 20, column 21`, with the POM named in that line or in the `The project ... (/p/pom.xml) has 1 error` line above it
- Gradle: `Build file '/p/build.gradle' line: 12` (or `Settings file`), with the text under "What went wrong"
- Kotlin build scripts: `e: file:///p/build.gradle.kts:12:5: Unresolved reference: x`

Errors without a place, such as a dependency that cannot be downloaded, are only in the message and in the log. The whole build output is in the language server log (`dev: open language server logs`, `intellij`), each line starting with `[import]`. Only the last 300 lines of an import are searched for errors.

**Projects with Maven and Gradle.** When a folder has both a `pom.xml` and a Gradle build and `intellij.buildTool` is not set, the server asks which build tool to use, with one button per tool. If you close that question, the import of the folder waits, and the proxy shows "Choose a build tool to start the project import." with a **Choose build tool** button, which makes the server ask again. Until then the code actions menu offers **Choose build tool** in place of **Reload project**. To skip the question for good, set `intellij.buildTool` (see [Settings](../README.md#settings)).

**Clearing the caches** is not offered. JetBrains' VS Code extension does it by stopping the server, deleting its index folder and starting it again; the proxy cannot stop and start the server inside Zed. See [Troubleshooting](#troubleshooting) for the manual way.

How it works: the proxy sends the server `intellij/reloadWorkspace` with the `initializationOptions` of the settings as they are now, as JetBrains' extension does. It has them from the start and from every settings change Zed reports. Only one reload runs at a time. Zed has no command for extensions, so the proxy offers it as a code action with a command of its own, and as buttons on its messages (`window/showMessageRequest`). It watches `intellij/importLog` for failures and `intellij/workspaceImportStatus` for folders that wait for a build tool, keeps the last lines of the build output, and sends the errors it finds as diagnostics (`textDocument/publishDiagnostics`).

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

### The debug panel

The IntelliJ debugger sends the build output and the program output to the **Console** tab. Zed draws the console in the theme's muted gray, so the extension colors that output: normal text color for output, red for `stderr`. Colors the program writes itself (for example Spring Boot's log colors) are kept.

Zed arranges the debug panel by itself, and remembers the arrangement **per debug adapter**. For `intellij_jvm` it starts with three panes side by side (Frames and Breakpoints, Console and Variables, Terminal), even if you arranged the JDTLS debugger (`Java`) differently. To get one large pane with tabs, drag the tabs (Console, Variables, Terminal) onto one pane once; Zed keeps that layout for the next `intellij_jvm` sessions. The same works for `intellij_gradle` and `intellij_bazel`.

The **Terminal** tab shows the `build` task of `.zed/debug.json`. Frames and Variables stay empty until the program stops at a breakpoint.

While no thread is stopped, the thread picker shows a single entry, **All threads**: the server lists the real threads only while the program is stopped (the server itself calls this entry `dummy thread`). Pausing it pauses the whole program. After the session ends, Zed keeps showing the last list, so this entry can stay visible then too.

The **Console** tab may stay empty while the program runs until you move the mouse over the debug panel or click into it. This is a drawing problem in Zed ([zed-industries/zed#67997](https://github.com/zed-industries/zed/issues/67997)): the output has already arrived and shows up as soon as Zed redraws the panel.

### Clickable stack traces

Stack traces in the **Console** tab link to your code. Every line of a class from your project gets a dimmed link at its end:

```text
	at dev.example.demo.Boom.explode(Boom.java:17) zed://file/Users/me/demo/src/main/java/dev/example/demo/Boom.java:17
```

Hold `cmd` (`ctrl` on Linux) and click the link to open the file at that line.

- The server finds the file of each frame (`jetbrains.stackTrace.resolve`), so classes with the same name in different modules end up in the right file.
- Logger output that puts the jar after the frame, like `(App.java:20) ~[classes/:na]` from Logback, is linked too.
- Frames of the JDK and of libraries stay as they are, so long traces from Spring or Tomcat do not fill up with links.
- Zed's console does not open plain file names, only URLs, so the link is a `zed://` URL. Zed hands it to the operating system, which passes it to the Zed app registered for `zed://`. With more than one Zed installed (for example Zed and Zed Preview), the file can open in the other one.
- Not on Windows: a `zed://file` link cannot carry a drive letter path.
- The server looks up each class once. While it is busy (for example indexing), output waits at most 2 seconds for it, and after 3 failed lookups in a row the links stay off until you start the debugger again. Zed's restart button keeps them off, because it reconnects to the same debug session.

### Input for the program

A program started with the debugger can read from `System.in`, for example with a `Scanner` or a `BufferedReader`. Type the text into the input line at the bottom of the **Console** tab and press `enter`:

- While the program runs (no thread is stopped), every line goes to the program, with a line break at its end. An empty line sends just the line break, for a program that waits for `enter`.
- While the program is stopped at a breakpoint, the line is evaluated as an expression, as before. To send a line to the program then, start it with `<`, for example `< 42`. The `<` and one space after it are left out. The program reads the line once it runs again. `<` works while the program runs too.
- Hovers, the watch list and the variables list never send input. Two Zed actions count as typed lines, because Zed sends them the same way: "watch expression" in the console and "evaluate selected text" in the editor. While the program runs, their text goes to the program.
- In a session attached to a running JVM the debugger does not own the program's input. There only a line that starts with `<` is sent, and the server answers it with an error.

Zed writes the typed line into the console as `> 42`, followed by an empty `<` line, the empty result of the "evaluation". If the line did not reach the program (for example after the program ended), the console shows the server's error instead.

Limits:

- There is no end of input (`ctrl-d`): the server offers no way to close the program's `System.in`, so a loop that reads until the input ends (`while (scanner.hasNextLine())`) never finishes by itself. Stop the session, or let the program end on a word such as `quit`.
- Input is sent line by line. A program that reads single key presses, or hides a password, gets the whole line only after `enter`.
- A line typed before the program asks for it is kept in the program's input until it reads it.
- Not tried with a real server and Zed yet; see `examples/basic/TESTING.md`.

How it works: the IntelliJ server starts the program itself, also with `"console": "integratedTerminal"`, and holds its standard input. JetBrains' VS Code extension sends what is typed in its terminal with the debugger request `intellij/processInput`. Zed's console sends every line as an `evaluate` request (context `repl`), also while the program runs. The debug relay in the proxy follows whether a thread is stopped (from the `stopped` and `continued` events and the editor's continue and step requests) and turns a line meant for the program into `intellij/processInput`. It answers Zed's `evaluate` with the server's answer to that request.

## What works and what does not

Tested on macOS with Maven projects, Spring Boot 4.2 and JPA (see [`examples/`](../examples)).

**Works**

- Completion, including auto import with the package shown (`List (java.util)`), and parameter names as placeholders in a completed method (see [Parameter names in completion](#parameter-names-in-completion)) and a `;` after a `void` method that ends a statement (see [Semicolons after void methods](#semicolons-after-void-methods)). Types from `java.awt`, `com.sun`, `sun`, `jdk`, `org.graalvm` and `io.micrometer.shaded` are sorted to the end of the list, so `java.util.List` comes before `java.awt.List`. They can still be picked. An item the server lists twice (a record's constructor) is shown once.
- Diagnostics and IntelliJ inspections, for example raw types and unused variables
- `TODO`, `FIXME` and `XXX` comments as diagnostics, like with JDTLS (see [TODO comments](#todo-comments))
- Quick fixes and code actions
- Snippets in code (`sout`, `fori`, `psvm`, ...) and templates for a new file (`class`, `record`, ...), see [Snippets and new files](#snippets-and-new-files)
- Code actions that generate getters, setters, constructors, `equals()` and `hashCode()` and a builder, and "Add unimplemented methods", see [Generating code](#generating-code)
- Go to test and back to the tested class from the code actions menu, see [Go to test](#go-to-test)
- Javadoc after `/**`, with `@param`, `@return` and `@throws`, see [Javadoc](#javadoc)
- Hover documentation, go to definition, find references, rename, formatting, inlay hints
- Renaming a public class also renames its file, also when only the case changes (`PersonDTO` → `PersonDto`) on macOS and Windows. Zed would refuse that rename there, since the disk sees the new name as the file itself, so the proxy renames the file in two steps through `PersonDto.java.case-rename`
- Go to definition into the JDK and into dependencies, with sources where they exist and a signature stub where they do not
- Debugging of `main` methods and of single tests, including Spring Boot apps
- Spring: missing beans ("Could not autowire. No beans of 'X' type found")
- Spring Data: wrong property names in derived queries (`findByMail` → "Cannot resolve property 'mail'")
- Spring Data: completion of query method names from the entity's fields (see [Spring Data query methods](#spring-data-query-methods))
- JPQL: completion of entity fields inside `@Query`
- `application.properties` and `application.yml`: completion of Spring Boot keys, and go to definition on a key in properties files (see [Spring Boot properties files](#spring-boot-properties-files))
- Progress of the Maven or Gradle import in the status bar, with the build output in the language server log
- Reloading the project without a restart, and the errors of a failed import as a message and as diagnostics on the build file (see [Reloading the project](#reloading-the-project))
- Links in hover documentation to classes without sources open their signature stub
- `pom.xml`: completion of dependency coordinates from the local Maven repository and of `${...}` properties (see [Maven pom.xml files](#maven-pomxml-files))
- Lombok: completion, diagnostics and go to definition on generated members, and debugging (see [Lombok](#lombok))

**Does not work (yet)**

These are limits of the JetBrains server, not of Zed or this extension:

- Spring: no warning for unknown properties in `@Value("${...}")`
- Completion of values in `application.properties` (the server knows a key's type and default, not its allowed values)
- Anything else in `pom.xml`: hover, go to definition, diagnostics (use the XML extension's language server for element names and validation)
- Method bodies of classes without sources (the server only produces signature stubs, it does not run a full decompiler)
- Parameter names for a class with several constructors: the server lists them as one item without parameters, so `new Car(` gets empty parentheses (see [Parameter names in completion](#parameter-names-in-completion))

If you miss one of these, ask JetBrains for it, since they want feedback on the extension.

## Resource use

Almost all memory and CPU goes to the server itself, a Java program. The proxy between Zed and the server is small: a few MB of memory and no CPU while you do not type.

**The server**

- On the **first start** it indexes the JDK and all dependencies of the project. That keeps a few CPU cores busy for some minutes. Zed shows the progress in the status bar. Later starts reuse the indexes (see [Files on disk](#files-on-disk)) and are much faster.
- It may use up to **2 GB of memory** by default. Change the limit with `jvm_args`, for example `"jvm_args": ["-Xmx1g"]` for a small project or `["-Xmx4g"]` for a large one. With too little memory the server gets slow and can stop with an `OutOfMemoryError` in its log.
- **Every project folder runs its own server.** Two Zed windows with two projects start two servers. Close projects you do not need.

**The proxy**

The proxy is built to add as little as possible on top of the server:

- Messages pass through as they are. The proxy reads a message only when one of its features needs it, and then only once.
- Zed asks for code actions every time the cursor stops, to decide whether to show the light bulb. The proxy's own actions need the class's fields and methods from the server. It remembers them until the file changes, so moving the cursor around costs the server no extra work. The tests of the class are looked up at most once every 10 seconds per file.
- Completion checks for the proxy's own suggestions (new-file templates, Spring Data method names) look at the text around the cursor first and stop early where they have nothing to offer.
- In `pom.xml`, what the proxy found in the local Maven repository is kept for 30 seconds, so typing a group id does not read the repository again on every key.
- Archives with library sources are opened once and kept open (up to 16). Extracted files are reused as long as the archive does not change.
- Answers from the server that need no change (most completion lists, diagnostics) are sent on right away. They never wait behind the extraction of a library source.
- While nothing happens, the proxy sleeps. It wakes up about twice a second to check the server process. The debug relay checks for a reconnect at most four times a second while a debug session runs.

## Troubleshooting

First look at the logs: run `dev: open language server logs` in Zed and choose `intellij`. The first lines also show the path of the server's own log file.

**"Cannot run program "mvn"" / completion knows nothing about your dependencies**
Maven is not installed or not on your `PATH`. Install it (`brew install maven`, `sdk install maven`, or your package manager), quit Zed completely and open it again. Or add the Maven wrapper (`mvnw`) to your project.

**"Another language server already uses the instance directory"**
A server for the same project is still running or still shutting down, often when the same folder is open in two Zed windows. On macOS and Linux the proxy stops a server that outlived its proxy, so a restart after a stop during indexing works again. If you still see the message, wait a few seconds and run `editor: restart language server`. If it keeps happening, look for old processes (`ps aux | grep intellij-server`) and stop them.

**"The IntelliJ language server is proprietary … set accept_eula"**
You listed `intellij` but did not accept the agreement yet. Read it and set `"accept_eula": true` (see [Settings](../README.md#settings)).

**The server starts, but nothing works / "not licensed"**
Activate a license or trial (see [License](#license)) and restart the language server.

**Go to definition into libraries or debugging does not work**
The proxy is too old. This happens if `lsp_proxy_path` points to an old build, or if a proxy was copied into the extension folder by hand (`just proxy-install`). Delete `…/extensions/work/java/bin/intellij-lsp-proxy` and restart Zed, or rebuild the proxy.

**"java-lsp-proxy only runs JDTLS"**
`lsp_proxy_path` in `lsp.intellij.settings` still names `java-lsp-proxy`. The IntelliJ server has its own proxy now: point the setting at `intellij-lsp-proxy` (`cargo build --release -p intellij-lsp-proxy`), or remove it to use the downloaded one.

**"intellij-lsp-proxy only runs the IntelliJ server"**
The other way round: `lsp_proxy_path` in `lsp.jdtls.settings` names `intellij-lsp-proxy`. Point it at `java-lsp-proxy`, or remove it to use the downloaded one.

**The debugged app keeps running after Zed is closed ("Port 8080 already in use")**
Older proxies left a launched program running when Zed quit during a debug session. The proxy now ends running debug sessions when Zed goes away or the language server shuts down (a program you attached to is only detached, not stopped). As a last resort it stops every process the IntelliJ server started and left behind (this can include a Gradle daemon, which starts again on the next build): first with SIGTERM, so Spring Boot shuts down cleanly, and after 5 seconds with SIGKILL. This applies on macOS and Linux; on Windows the server's process tree is ended when the proxy stops it. If an old process still holds the port, find it with `lsof -i :8080` (Windows: `netstat -ano | findstr :8080`) and stop it.

**The debug console stays empty until you move the mouse over it**
This is a bug in Zed, not in the extension or the server: Zed does not redraw the Console tab when new output arrives ([zed-industries/zed#67997](https://github.com/zed-industries/zed/issues/67997)). The output is not lost. Move the mouse over the debug panel or click into it to see it.

**No completion in `application.properties` or `application.yml`**
The server is only used for `.properties` and `.yml` files if you list it for the `Properties` and `YAML` languages too (see [Spring Boot properties files](#spring-boot-properties-files)). Listing it for `Java` is not enough. Add the block, then run `editor: restart language server`.

**The status bar shows nothing while the project imports**
The proxy turns the server's import notifications into progress ("Importing project"). Older proxies did not. The build tool's output is in the language server log, each line starting with `[import]`. A failed import also shows a message with its first error lines and a **Reload project** button. With several folders the progress stays until the last one is done, also when one of them fails.

**A dependency added to `pom.xml` or `build.gradle` is unknown**
The server has not imported the changed build file yet. Pick **Reload project** from the code actions menu, in `pom.xml` or on the `package` line of a Java file (see [Reloading the project](#reloading-the-project)). Older proxies had no reload; there, run `editor: restart language server`.

**The import waits for a build tool**
The folder has both Maven and Gradle files. Press **Choose build tool** on the message, or pick it from the code actions menu, and answer the server's question. Or set `intellij.buildTool` and run `editor: restart language server`.

**Clearing the caches**
If the server keeps showing errors that are not there, or the index seems broken, delete the project's index and let the server build it again. Zed cannot do this while the server runs:

1. Find the index folder: the language server log names it at the start, `Index directory of this project: ...`.
2. Quit Zed, so the server stops.
3. Delete that folder. Without that log line, delete the indexes folder from [Files on disk](#files-on-disk); every project is then indexed again.
4. Open Zed again. The first start indexes the JDK and the dependencies again, which takes some minutes.

**No completion in `pom.xml`**
The XML extension must be installed, and the server must be listed for the `XML` language (see [Maven pom.xml files](#maven-pomxml-files)). Only artifacts that are already in your local Maven repository are offered.

**The first start takes long**
The first start downloads about 390 MB, checks and unpacks it (see [Download check](#download-check)) and indexes the JDK and your dependencies. Later starts are much faster. Zed runs one request of an extension at a time, so while the server is downloaded and unpacked, other servers of this extension (JDTLS, Gradle) may start only after it.

**"The downloaded IntelliJ server … did not match its expected checksum"**
The downloaded archive is not the one JetBrains published the SHA-256 for, for example because the download broke off. It was deleted. The extension waits an hour before it downloads the same version again, so that a wrong archive on JetBrains' side is not downloaded on every start; until then the message says "was not downloaded again". An installed older version keeps working in the meantime. If it keeps happening, [open an issue](https://github.com/NeikiDev/java/issues).

**"Failed to download the IntelliJ server checksum" / "Unexpected IntelliJ server checksum"**
The `.sha256` file next to the archive could not be read, so the archive was not downloaded. Check that `download.jetbrains.com` is reachable (company proxy, firewall). An installed older version keeps working in the meantime.

**Completion shows up later than with other language servers (TypeScript, for example)**
The time goes to the server, not to the proxy: the proxy adds about 1 ms for a list of 100 suggestions. The server marks every list as incomplete, so Zed asks it again on each key you type and cancels the request it was still waiting for. Each request runs IntelliJ's completion from the start, and the answer comes only when all of it is done. A server like TypeScript's answers once with the whole list, and Zed filters that list while you type. So while you type quickly, the list appears one server answer after your last key. Once it is open, Zed filters it at once and replaces it when the next answer arrives. To see how long the server takes, add `"log": { "lsp": "trace" }` to your Zed settings, type in a Java file and run `zed: open log`: the lines `Took … to receive response to "textDocument/completion"` show the time of each answered request. The times are higher right after the start, while the server still indexes.

**High CPU or memory use**
Right after opening a project the server indexes, which uses a lot of CPU for some minutes (see [Resource use](#resource-use)). If memory is the problem, lower the limit with `jvm_args`, for example `"jvm_args": ["-Xmx1g"]`, and restart the language server. Look for old server processes too (`ps aux | grep intellij-server`): each one keeps its memory until it ends.

## Files on disk

| What | Where (macOS) | Size |
|---|---|---|
| Server download | `~/Library/Application Support/Zed/extensions/work/java/intellij/<version>/` | about 1.6 GB |
| Per-project server folder and logs | `~/Library/Caches/intellij-<hash>/` | small |
| Indexes | `~/Library/Caches/JetBrains/IntelliJServer/` | about 1 GB for a small Spring project, grows with projects |
| Library sources cache | `$TMPDIR/intellij_library_sources-<uid>/` | small |

On Linux the extension folder is `~/.local/share/zed/extensions/work/java/`, on Windows `%LOCALAPPDATA%\Zed\extensions\work\java\`. After an update the extension keeps the new and the previous server version and deletes older ones. While a version is installed, its archive (about 400 MB) is kept in a hidden file in the `intellij` folder until it is unpacked, so an install needs about 1.7 GB of free space. To free all space, delete the folders above. The index folder of one project is named in the language server log (`Index directory of this project: ...`), see [Clearing the caches](#troubleshooting).
