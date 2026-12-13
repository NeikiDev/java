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
- [ ] Optional, needs a local change: in `src/intellij.rs`, let `expected_sha256` return `Ok("0".repeat(64))`, rebuild, move `intellij/` away, restart. Expected: the error says the downloaded IntelliJ server "did not match its expected checksum", the server does not start, and `intellij/` holds no `.archive` file, no `.tmp` folder and no `server/` folder, but a hidden `.<hash>.rejected` file. Restart the language server once more: the error now says "was not downloaded again" and nothing is downloaded. Undo the change and delete the `.rejected` file
- [ ] Optional, the same change with an older server still installed: the older server starts, and `zed: open log` shows "Failed to update intellij, falling back to local installation" with the checksum error
- [ ] `intellij_server_path` pointing to a server folder still starts that server, with no download

## Reloading the project
- [ ] Code actions (cmd-.) on the `package` line of `App.java` offer "Reload project" (last in the list). Picking it shows "Importing project" in the status bar, then "Project reloaded."
- [ ] Code actions elsewhere in `App.java` do not offer it while the import is fine
- [ ] Break `pom.xml` outside Zed (remove the `<version>` of the gson dependency), then pick "Reload project" on the `package` line: the message "The project import failed:" shows the Maven error lines as a code block and a "Reload project" button, and no "Project reloaded." follows. `pom.xml` shows the error on the line of the dependency. Code actions anywhere in `App.java` now offer "Reload project"
- [ ] Restore `pom.xml` and press "Reload project" on the message: the import succeeds and the error in `pom.xml` is gone
- [ ] Change `pom.xml` in Zed (add a blank line) and save: "pom.xml changed. Reload the project to apply the change?" appears. Note whether "Importing project" shows in the status bar before you answer (then the server imports on its own, and "Reload project" on the question does nothing). Otherwise "Reload project" starts the import
- [ ] With a Gradle project: add a `build.gradle` error (`implementatio 'x:y:1'`), reload from the `package` line: the message shows Gradle's "What went wrong" text, and opening `build.gradle` shows the error on that line
- [ ] Add an empty `build.gradle` next to `pom.xml`, without `intellij.buildTool`, and restart the server: the server asks which build tool to use with one button per tool. Close the question: "Choose a build tool to start the project import." appears with "Choose build tool", which asks again. Remove `build.gradle` afterwards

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

## Refactorings that ask questions
- [ ] The proxy log (`dev: open language server logs`, `intellij`) shows `Refactorings that ask for a choice: true` at startup, and `initialize` in the RPC messages carries `"lazyIntentions": true` in its `initializationOptions` and `actionChooser`, `conflictView` and `editOptions` under `capabilities.experimental`
- [ ] Code action (cmd-.) on `unused` in `App.java` still offers the quick fix, and choosing it changes the code (code actions are computed lazily now). Try two or three other quick fixes too ("Add unimplemented methods", generate a getter, an import): this setting changes how every code action is carried out
- [ ] In `App.main`, type `Date when = null;` without an import. The quick fix to import the class shows a notification "Choose ..." with a button for `java.util.Date` and one for `java.sql.Date` (and maybe more). Click `java.util.Date`: `import java.util.Date;` is added
- [ ] Same again, but close the notification: nothing changes
- [ ] Select the two lines in the `for` loop of `App.main`, code actions (cmd-.), "Extract method": a notification lists the options (name, visibility, checkboxes) with OK, Change options and Cancel. OK extracts the method with the name the server chose; `F2` renames it
- [ ] Undo, extract again, click Change options: each checkbox asks Yes or No, a dropdown (visibility) shows one button per choice, then the list comes back with the new values. OK uses them (for example `public`)
- [ ] Undo, extract again, click Cancel (or close the notification): nothing changes
- [ ] Code actions on the name of `Greeter.greet`: "Change signature" (if offered) shows the options notification; Cancel leaves the code as it is
- [ ] A change with conflicts (for example "Make static" on `Greeter.greet`, which uses the field `salutation`, if the server offers it): a warning lists the conflicts as `Greeter.java:<line>: ...` with Continue and Cancel. Cancel leaves the code, Continue makes the change
- [ ] Answer slower than 2 minutes on Extract method: note what Zed and the server do (Zed stops waiting after `global_lsp_settings.request_timeout`)
- [ ] After "Reload project" (code actions on the `package` line): the `Date` import still asks its question
- [ ] Set `"interactive_refactorings": false` in `lsp.intellij.settings`, restart the server: the log shows `Refactorings that ask for a choice: false`, the quick fix on `unused` still works. Note what the server does for the `Date` import and Extract method without the questions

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
- [ ] Add `"lsp": { "intellij": { "settings": { "accept_eula": true, "intellij.buildTool": "maven" } } }`: the log shows `The IntelliJ settings changed: reloading the project`, the server answers `intellij/reloadWorkspace` without an error, "Importing project" shows up in the status bar again, and "Project reloaded." is shown at the end
- [ ] Save the file again without a change, or change a setting outside `lsp.intellij` (a theme): no reload
- [ ] After the reload: completion, diagnostics and go to definition still work in `App.java`
- [ ] Add `"intellij.workspace.reloadOnBuildFileSave": "prompt"`, then change `intellij.jdkForSymbolResolution`: a question asks whether to reload the project, shown once, and nothing is reloaded. Save again: no second question. Press "Reload project" on it: the project is reloaded, and the RPC messages show the new `defaultSdk` in `intellij/reloadWorkspace`
- [ ] Switch to `"never"` and change `intellij.jdkForSymbolResolution` again: no question, no reload. "Reload project" on the `package` line of `App.java` reloads with the new value
- [ ] Switch back to `"always"` and change `intellij.jdkForSymbolResolution` once more: it is reloaded by itself
- [ ] Change only `intellij.completion` (`"caseSensitivity": "all"`): no reload
- [ ] Set `"intellij.workspace.reloadOnBuildFileSave": "sometimes"` and restart the server: it does not start, and the message names the allowed values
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

## Input for debugged programs
- [ ] Gutter Debug on `Ask.main`: the Console tab shows `What is your name?`. Type `Ada` in the console's input line and press `enter`: the console shows `> Ada` and an empty `<` line (no error), then `Hello, Ada!`
- [ ] Answer `How old are you?` with `36`: `Ada is 36 years old.`, then the session ends
- [ ] Press `enter` on an empty input line while `Ask` waits: the program gets an empty line (`Hello, !`)
- [ ] Breakpoint on the `How old are you?` line, debug `Ask`, answer the name: it stops there. Type `name.length()`: the console shows the value (evaluated, not sent to the program). Type `< 36` and continue (F5): `Ada is 36 years old.`
- [ ] Stopped at that breakpoint, type `36` without `<` and continue: it was evaluated (the console shows the value or an evaluation error), the program still waits; type `36` now: it reaches the program
- [ ] Hover a variable and add a watch while stopped: values as before, nothing reaches the program
- [ ] "Debug Ask (IntelliJ, internal console)" from `.zed/debug.json`: input works the same. If the console shows an error from the server instead, note its text
- [ ] Restart the session (restart button) while stopped at the breakpoint: in the new session, typed lines go to the program again
- [ ] If the input line is still there after `Ask` ended, type a line: the console shows an error or nothing, Zed does not hang
- [ ] Attach to a JVM (`Attach to JVM` example in docs) and type a line while it runs: it is evaluated as before (the debugger's error), nothing is sent. Type `< x`: the console shows the server's error (an attached JVM has no input from the debugger)
- [ ] While `Ask` waits for the name, step over a line at a breakpoint and type an expression right after the step: it is evaluated, not sent to the program
- [ ] The proxy log has no `debug session relay ended` warning after these steps
