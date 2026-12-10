# IntelliJ LSP in Zed: test checklist

Logs: `zed: open log` and, for the server, the language server log view
(`dev: open language server logs`, pick `intellij`).

## Startup
- [ ] Opening `App.java` starts `intellij` (download ~390 MB on first start)
- [ ] Maven import finishes, no red squiggles on `import com.google.gson...`

## Server download check
The server lives in the extension's work folder, `intellij/<version>/server/` (macOS: `~/Library/Application Support/Zed/extensions/work/java/`, Linux: `~/.local/share/zed/extensions/work/java/`, Windows: `%LOCALAPPDATA%\Zed\extensions\work\java\`).
- [ ] With a server installed before this check existed: rebuild the extension and restart the language server. The old server starts again, nothing is downloaded
- [ ] Quit Zed, move the `intellij` folder away, open Zed and `App.java`: the status bar shows "Downloading", then the server starts and works. Note how long it took from "Downloading" to the Maven import
- [ ] Afterwards `intellij/` holds only `<version>/` and `.update_checked`: no `.archive` file and no `.tmp` folder is left
- [ ] `intellij/<version>/server/bin/intellij-server` and `server/EULA.txt` exist. macOS: `jbr/Contents/Home/legal/java.se/LICENSE` is a normal file with the license text. Linux: `ls -l server/jbr/lib/jexec server/jbr/lib/jspawnhelper` shows both as executable
- [ ] Debugging `main` still works (needs the bundled Java runtime's executable helpers)
- [ ] Optional, needs a local change: in `src/intellij.rs`, let `expected_sha256` return `Ok("0".repeat(64))`, rebuild, move `intellij/` away, restart. Expected: the error says the downloaded IntelliJ server "did not match its expected checksum", the server does not start, and `intellij/` holds no `.archive` file, no `.tmp` folder and no `server/` folder. Undo the change
- [ ] Optional, the same change with an older server still installed: the older server starts, and `zed: open log` shows "Failed to update intellij, falling back to local installation" with the checksum error
- [ ] `intellij_server_path` pointing to a server folder still starts that server, with no download

## Editing
- [ ] Completion on `greeter.` in `App.java` lists `greet`, `shout`
- [ ] Pick `greet` from that list: `greet(person)` is inserted with `person` selected, type to replace it
- [ ] Type `new Greet` and pick the constructor: `new Greeter(salutation)` with `salutation` selected
- [ ] Type `new Perso` and pick the record's constructor (`Person dev.example.demo(String name, int age)`, listed once): `new Person(name, age)` with `name` selected, `tab` goes to `age`
- [ ] Write `greeter.greet(person);`, change `greet` to `gre` (cursor right before `(`), press `tab` on `greet`: `greeter.greet(person);`, no `()()`
- [ ] Type `new ArrayList` and pick the constructor with `int initialCapacity`: `new ArrayList<>(initialCapacity)` with `initialCapacity` selected (if the server inserts `<>`)
- [ ] Hover on `Gson` shows Javadoc
- [ ] `int unused = 42;` shows an "unused" inspection warning
- [ ] Code action (cmd-.) on `unused` offers a quick fix
- [ ] Inlay hints on the `var` lines and the stream chain
- [ ] Rename `Greeter.greet` (F2) updates `App.java` and `GreeterTest.java`
- [ ] Rename the record `Person` (F2) to `PersonData`: `Person.java` becomes `PersonData.java`, `App.java` and `Greeter.java` use the new name
- [ ] Rename it to `PERSONDATA`, then back to `Person` (only the case changes): the file is renamed each time, also on macOS and Windows. No `.case-rename` file is left in the folder. The proxy log shows `Renaming ... in two steps, since the disk ignores case` on macOS and Windows only
- [ ] Format document works

## TODO comments
- [ ] `Greeter.java`: `TODO: greet in the person's language` and `FIXME toUpperCase() depends on the default locale` are underlined (information, source `todo`)
- [ ] Both are listed in the diagnostics panel (cmd-shift-m), next to the server's own diagnostics
- [ ] The `// TODO` inside the string `NOT_A_TAG` is not reported
- [ ] Add `// XXX check` on a new line: it shows up after the next diagnostics refresh, and goes away when the line is deleted
- [ ] Edit the line above a tag: the tag's underline stays on the tag
- [ ] Set `"todo_tags": []` in `lsp.intellij.settings`, restart the server: no tags are reported. Set `"todo_tags": ["HACK"]`: only `HACK` comments are reported
- [ ] The proxy log (`dev: open language server logs`, `intellij`) shows `TODO comments reported as diagnostics: [...]` at startup

## Snippets and new files
- [ ] In a method, type `sout`: `System.out.println()` is offered
- [ ] In a class, type `psvm`: a `main` method is offered
- [ ] Create `src/main/java/dev/example/demo/Invoice.java`, type `cl`: "class, New class" inserts the package and `public class Invoice { }`, with the cursor inside
- [ ] Create another file, type `rec`, `en` or `int`: record, enum, interface and annotation are offered the same way
- [ ] Above `Greeter.greet`, type `/**`: "/** */ Javadoc" is offered at once, `enter` inserts the comment with `@param` and `@return`, `tab` moves from the summary to each tag
- [ ] Type `2 * 3` in a method: no completion menu opens after the `*`

## Navigation
- [ ] Go to definition on `Person::isAdult` jumps to `Person.java`
- [ ] Find references on `Greeter.greet`
- [ ] Go to definition on `List.of` opens JDK source (read-only file)
- [ ] Go to definition on `GsonBuilder` opens Gson source (needs the sources jar)
- [ ] Links in hover docs open in Zed
- [ ] Code actions (cmd-.) anywhere in `Greeter.java`, also on the `package` line, offer "Go to test GreeterTest", which opens `GreeterTest.java`
- [ ] Code actions in `GreeterTest.java` offer "Go to tested class Greeter", which opens `Greeter.java`
- [ ] `Person.java` has no test: no "Go to test" action
- [ ] Create `src/test/java/dev/example/demo/PersonTest.java` with an empty class: within 10 seconds, `Person.java` offers "Go to test PersonTest"

## Debugging
- [ ] Breakpoint in `App.main`, gutter Debug button stops there
- [ ] Variables and call stack are shown
- [ ] Step into `greeter.greet` works
- [ ] "Debug App (IntelliJ)" from `.zed/debug.json` works
- [ ] Program output: compare both debug.json entries (`integratedTerminal` default vs `internalConsole`)
- [ ] Restarting a debug session works
- [ ] Stack traces: add `throw new IllegalStateException("boom");` at the end of `App.main` and debug App. In the Console tab, the `at dev.example.demo.App.main(App.java:…)` line ends with a dimmed `zed://file/…/App.java:…` link; cmd-click opens `App.java` at that line. JDK lines (`at java.base/…`) have no link
- [ ] Gutter Debug on `GreeterTest.greetsByName` runs the single test
- [ ] Gutter Debug on the parameterized test runs both cases
