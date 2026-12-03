# IntelliJ LSP in Zed: test checklist

Logs: `zed: open log` and, for the server, the language server log view
(`dev: open language server logs`, pick `intellij`).

## Startup
- [ ] Opening `App.java` starts `intellij` (download ~390 MB on first start)
- [ ] Maven import finishes, no red squiggles on `import com.google.gson...`

## Editing
- [ ] Completion on `greeter.` in `App.java` lists `greet`, `shout`
- [ ] Hover on `Gson` shows Javadoc
- [ ] `int unused = 42;` shows an "unused" inspection warning
- [ ] Code action (cmd-.) on `unused` offers a quick fix
- [ ] Inlay hints on the `var` lines and the stream chain
- [ ] Rename `Greeter.greet` (F2) updates `App.java` and `GreeterTest.java`
- [ ] Format document works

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

## Debugging
- [ ] Breakpoint in `App.main`, gutter Debug button stops there
- [ ] Variables and call stack are shown
- [ ] Step into `greeter.greet` works
- [ ] "Debug App (IntelliJ)" from `.zed/debug.json` works
- [ ] Program output: compare both debug.json entries (`integratedTerminal` default vs `internalConsole`)
- [ ] Restarting a debug session works
- [ ] Gutter Debug on `GreeterTest.greetsByName` runs the single test
- [ ] Gutter Debug on the parameterized test runs both cases
