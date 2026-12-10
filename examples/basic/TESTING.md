# IntelliJ LSP in Zed: test checklist

Logs: `zed: open log` and, for the server, the language server log view
(`dev: open language server logs`, pick `intellij`).

## Startup
- [ ] Opening `App.java` starts `intellij` (download ~390 MB on first start)
- [ ] Maven import finishes, no red squiggles on `import com.google.gson...`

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

## Settings changes while the server runs
Edit `.zed/settings.json` of this example and save it each time. Watch the status bar and the server log (`dev: open language server logs`, `intellij`).
- [ ] Startup: in the RPC messages of the server log, `initialize` carries `"bazelSettings": { "file:///…/basic": { "build": true } }` in its `initializationOptions`, and the server starts normally
- [ ] Add `"lsp": { "intellij": { "settings": { "accept_eula": true, "intellij.buildTool": "maven" } } }`: the log shows `The IntelliJ settings changed: reloading the workspace`, the server answers `intellij/reloadWorkspace` without an error, and "Importing project" shows up in the status bar again
- [ ] Save the file again without a change, or change a setting outside `lsp.intellij` (a theme): no reload
- [ ] After the reload: completion, diagnostics and go to definition still work in `App.java`
- [ ] Add `"intellij.workspace.reloadOnBuildFileSave": "prompt"`, then change `intellij.jdkForSymbolResolution`: a message says to run `editor: restart language server`, shown once, and nothing is reloaded. Save again: no second message
- [ ] Switch to `"never"` and change `intellij.jdkForSymbolResolution` again: no message, no reload
- [ ] Switch back to `"always"`: the change from the previous steps is reloaded now
- [ ] Set `"intellij.workspace.reloadOnBuildFileSave": "sometimes"` and restart the server: it does not start, and the message names the allowed values
- [ ] Edit and save `pom.xml` (needs Zed's XML extension and `intellij` for `XML`, see the README): the server imports the project by itself, once; the proxy does not log a reload
- [ ] Set `"intellij.bazel.build": "no"` and restart: the server does not start, and the message says the setting must be true or false. Same for `"intellij.bazel.projectview": 1`

## Bazel (needs a Bazel project of your own)
- [ ] Set `"intellij.bazel.projectview"` to a `.bazelproject` file relative to the project folder and restart: the import uses it (server log)
- [ ] The same with an absolute path and with a path starting with `~/`
- [ ] Set `"intellij.bazel.build": false` and restart: the import runs `bazel build --nobuild` (server log)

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
