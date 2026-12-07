# Plan: "Implement methods" in IntelliJ mode

Status: **planned, not built**. This page is the design for whoever builds it. Nothing here has been tried against the real server yet; the [first tests](#first-tests-with-the-real-server) decide which plan to follow.

## What we want

A class implements an interface (or extends an abstract class) but lacks some of its methods:

```java
public interface OrderService {
    List<Order> findByCustomer(String firstName, String lastName);
    void cancel(long id);
}

public class OrderServiceImpl implements OrderService {   // error here
}
```

IntelliJ marks the class:

> Class 'OrderServiceImpl' must either be declared abstract or implement abstract method 'findByCustomer(String, String)' in 'OrderService'

The diagnostic's code is `class.must.implement.method`.

In the code actions menu (`cmd-.` / `ctrl-.`) on that error there should be **one** action, "Implement methods". It adds every missing method at once, with `@Override`, the real parameter names, the generic types filled in (`implements Comparator<Order>` gives `compare(Order o1, Order o2)`) and the imports it needs. No dialog and no choice: Zed cannot show one, and JDTLS does not ask either.

The same should work for anonymous classes (`new Runnable() { }`), enum constants with a body and records.

## How JDTLS does it

- A quick fix **"Add unimplemented methods"** (kind `quickfix`) is attached to the diagnostic. It inserts all missing methods in one edit, with `@Override`, a stub body (`// TODO Auto-generated method stub` and `throw new UnsupportedOperationException(...)`) and the imports. Also for anonymous classes and enum constants.
- A source action "Override/Implement Methods..." opens a picker. That needs a client-side command of the VS Code Java extension, so it does nothing in Zed. In Zed, only the quick fix is useful.

## Why the IntelliJ server does not offer it

In IntelliJ IDEA the error has the quick fix "Implement methods", but it opens a dialog to pick the methods. The server leaves out actions that need a dialog. It shows only "Make 'OrderServiceImpl' abstract" and the usual actions.

The server can ask the editor for choices and options (`intellij/chooseAction`, `intellij/editOptions`). It does that only when the editor announces these as experimental capabilities. The proxy announces none of them, see the first row of the roadmap in the [README](../README.md#planned). That is very likely why "Implement methods" is missing. This is not confirmed yet.

## What the server already gives us

Type a few letters of a missing method in the class body (`find`) and completion offers the whole method:

```
public List<Order> findByCustomer(String firstName, String lastName) {...}    OrderService
```

This is IntelliJ's "implement or override a member" completion. It knows the exact signature with parameter names and filled-in generics. Plan A builds on it.

## Plan A (preferred): build the action from the server's completion

The proxy already writes its own code actions ("Generate getters", "Generate builder" and so on) and merges them with the server's. See `crates/proxy/src/code_generation.rs` and `JavaFiles::code_actions` in `crates/proxy/src/java_files.rs`. "Implement methods" would be one more of these, but the method text comes from the server, not from the proxy.

1. **When to offer it.** Only when the `textDocument/codeAction` request carries a diagnostic with the code `class.must.implement.method` in `context.diagnostics`. Match the code, not the message, which is translated. Without that diagnostic the proxy does no extra work, so moving the cursor stays cheap. Respect `context.only` like `code_generation::may_offer` does: the kind is `quickfix`.
2. **Which class.** The diagnostic's range (the class name) and the cached `documentSymbol` result (`SymbolCache` in `java_files.rs`) give the class and its body.
3. **Ask for the methods.** Send `textDocument/completion` to the server at a position in the class body where a member can start, for example the start of the line with the class's closing `}`. The document is not changed.
4. **Pick the items.** Keep the items that implement a method (the label ends with `{...}`). Leave out those that only override (`toString()`, `equals()`, ...). How to tell them apart needs the real answers: maybe a field of the item, maybe the body (an override calls `super.`), maybe the method named in the diagnostic.
5. **Get the text.** `completionItem/resolve` each item for its final text (`textEdit` or `insertText`) and its imports (`additionalTextEdits`). Resolve them at the same time, with a timeout like `LOOKUP_TIMEOUT`.
6. **Build one edit.** Put all methods at the end of the class, indented like the rest of the class, as `code_generation.rs` does. Turn snippet syntax (`$0`, `${1:name}`) into plain text, because a code action edit is not a snippet. Merge the imports and drop duplicates; `java_source::imports_edit` can help.
7. **Answer.** Add the action after the server's actions: title "Implement methods", kind `quickfix`, `isPreferred: true`, `diagnostics` set to the matched diagnostic, and the `edit`.

Optional: if the edit takes too long to compute while the menu opens, offer the action without an edit and fill it in with `codeAction/resolve`. Check first whether Zed resolves code actions that come from the proxy.

**Open questions for plan A** (answered by the first tests):

- Does completion offer the methods with **no letters typed**? If it does not, we need the names first, for example from the supertypes' symbols, and ask once per name. Writing letters into the document to trick the server is not an option.
- Does resolving give the **whole method text** (annotation, body, imports)? If the server only finishes the method after the item is inserted (a command, or a `workspace/applyEdit` it sends), plan A does not work in this form.
- Are methods of super-interfaces and of abstract superclasses offered too?

## Plan B: let the server offer its own "Implement methods"

1. The proxy adds the experimental capabilities to the editor's `initialize` request, so the server sends `intellij/chooseAction` and `intellij/editOptions`.
2. The server may then offer "Implement methods" by itself.
3. When it is applied, the server asks which methods to implement. Zed has no dialog, so the proxy answers by itself: all of them.

Good: exactly IntelliJ's behavior, including code style and file templates. It is also the first step of the roadmap item "Refactorings with choices and options", which would bring more refactorings.

Hard: the capability names and the message formats are not documented. They have to be read from JetBrains' VS Code extension (Open VSX, the version named in the README roadmap). Every other action that asks for options would also need an answer from the proxy, or must not be offered. That is bigger work.

## Not planned: write the methods in the proxy

The proxy could open the interface, read its source and write the methods itself, like the getters and setters. It would have to resolve generics, super-interfaces, library types and imports by hand. It is a lot of work, and the server already knows all this. Only worth it if plans A and B both fail.

## First tests with the real server

Do these before writing code. Use any project with an interface and a class that does not implement all of it. In `dev: open language server logs`, choose `intellij`, and open the RPC messages to see the requests and answers.

1. **Empty prefix:** put the cursor on an empty line in the class body and open completion without typing (`ctrl-space`). Are the missing methods offered (`... {...}`)?
2. **Resolved text:** type the start of a missing method, pick the item and note what is inserted: `@Override`, body, imports. Copy the `completionItem/resolve` answer for that item from the log.
3. **Diagnostic:** in the `textDocument/codeAction` request on the error, check that `context.diagnostics` holds the diagnostic with `"code": "class.must.implement.method"`.
4. **Override vs implement:** compare a resolved item for a missing method with one for `toString()`. What tells them apart?

If 1 and 2 work, build plan A. If they do not, try plan B.

## When it is built

- Unit tests next to the others in `code_generation.rs` and `java_files.rs` (the fake server in the `java_files.rs` tests answers completion and resolve).
- A check in `examples/spring-boot/TESTING.md`.
- A row "Implement methods" in the table under "Generating code" in [intellij.md](intellij.md#generating-code).
- The README: switch the row in "What works with IntelliJ" to ✅ and remove the roadmap row.
