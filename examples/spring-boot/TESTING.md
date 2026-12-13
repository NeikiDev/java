# Spring Boot + JPA with the IntelliJ LSP: test checklist

Undo each "break it" edit after checking it. Items marked "known gap" are limits of the JetBrains server, see `docs/intellij.md` in the repository.

## Import
- [ ] Maven import finishes (LSP log, `intellij`), no red squiggles on `org.springframework...` imports

## Spring Data JPA (`CustomerRepository.java`)
- [ ] Completion while typing a new method: `List<Customer> findBy` suggests `findByName`, `findByEmail`, `findByActive`, `findByOrders`
- [ ] Accept `findByEmail`, type `A`: `findByEmailAnd` is offered, then the fields again, then `OrderBy` with `Asc` and `Desc`
- [ ] On a new line type `cou`: `countBy` is offered and inserted as `long countBy`
- [ ] On a new line type `findFirstByEm`: inserted as `Optional<Customer> findFirstByEmail`, with the import of `Optional` if it was missing
- [ ] Break it: rename `findByEmail` to `findByMail`, expect an error on the unknown property
- [ ] Completion inside `@Query`: after `c.` suggests `name`, `email`, `active`, `orders`
- [ ] Break it: in `searchByName` change `c.name` to `c.nme`, expect a JPQL error
- [ ] Break it: change `:name` to `:nam` in the query, expect a parameter mismatch
- [ ] Go to definition on `Customer` inside the JPQL string

## Parameter names in completion (`CustomerController.java`)
- [ ] In a method, type `service.reg` and pick `register`: `register(name, email)` is inserted, `name` is selected
- [ ] Type over `name`, press `tab`: `email` is selected. Press `tab` again: the cursor is behind `)`
- [ ] Type `service.activeC` and pick `activeCustomers`: `activeCustomers()` as before, no placeholder
- [ ] Type `service::reg` and pick `register`: `service::register` without parentheses
- [ ] Existing parentheses: write `service.activeCustomers();`, put the cursor behind `active`, delete `Customers`, type `C` and pick `activeCustomers` with `tab`: still `service.activeCustomers();`, no `()()`. Pick it again a few times: no new parentheses
- [ ] Same with arguments: write `service.register("a", "b");`, change `register` to `reg` (cursor before `(`), pick `register`: `service.register("a", "b");`, no placeholders and no extra `()`
- [ ] Cursor inside the name: in `service.activeCustomers();` put the cursor behind `activeC`, open completion (`ctrl-space`), pick `activeCustomers`: one `()` only
- [ ] Set `"guess_method_arguments": "off"` in `lsp.intellij.settings`, restart the server: `register()` with empty parentheses. The proxy log shows `Arguments of completed methods: off` at startup

## JPA entities (`Customer.java`, `PurchaseOrder.java`)
- [ ] Break it: change `mappedBy = "customer"` to `mappedBy = "owner"`, expect an error
- [ ] Break it: remove `@Id` from `PurchaseOrder`, expect an entity error

## Generating code (`Customer.java`)
- [ ] Code actions (cmd-.) on an empty line in the class offer "Generate setters" and "Generate constructor" (the getters already exist, so "Generate getters" is not offered)
- [ ] With the cursor on the field `email`, "Generate setter for 'email'" comes first
- [ ] "Generate equals() and hashCode()" is not offered here, because `Customer` is an `@Entity`
- [ ] In `CustomerService.java` it is offered: it adds both methods at the end of the class and imports `java.util.Objects`
- [ ] Undo, run "Generate setters" in `Customer.java`, open the menu again: "Generate setters" is no longer offered

## Add unimplemented methods
- [ ] Create `customer/CustomerByName.java` with `public class CustomerByName implements Comparator<Customer>, Supplier<List<Customer>> {}` (let completion import `Comparator`, `Supplier` and `List`): the class name gets the error "must either be declared abstract or implement abstract method"
- [ ] Code actions (cmd-.) on the class name offer "Add unimplemented methods". It adds `compare(Customer o1, Customer o2)` and `get()` with `@Override`, inside the class, indented like the file. Each body is `// TODO Auto-generated method stub` and `throw new UnsupportedOperationException("Unimplemented method 'compare'");` (with the method's name). The error is gone
- [ ] `toString()`, `equals()` and `hashCode()` are not added
- [ ] Imports: write `public class CustomerSet implements java.util.function.Supplier<java.util.Set<Customer>> {}` without imports. "Add unimplemented methods" adds `get()`, and `Set` is either imported once or written as `java.util.Set`
- [ ] Anonymous class: in a method write `Runnable r = new Runnable() {};`. On the error, "Add unimplemented methods" adds `run()` inside the braces
- [ ] Delete the files again

## Spring beans
- [ ] Break it: remove `@Service` from `CustomerService`, expect "no bean found" on the controller constructor
- [ ] Break it: change `${shop.greeting}` to `${shop.greting}`, expect an unresolved property warning. Known gap: the server does not report this yet
- [ ] Go to definition / hover on `${shop.greeting}` goes to `application.properties`
- [ ] Hover on `@Transactional`, `@RestController` shows Javadoc from Spring sources

## Web
- [ ] Break it: `@RequestParam String nme` in `search`, nothing should break (sanity check, no false positives)
- [ ] Find references on `CustomerService.register` finds the controller

## application.properties
- [ ] Type `spring.jpa.` on a new line: Spring Boot keys are offered with their type (`spring.jpa.show-sql`, ...)
- [ ] Go to definition on `spring.datasource.url` opens `DataSourceProperties`
- [ ] After `=`, no values are offered (expected, the server does not provide them)

## pom.xml (needs Zed's XML extension)
- [ ] In a new `<dependency>`, type `org.spr` inside `<groupId>`: groups from the local repository are offered (`org.springframework.boot`, ...)
- [ ] With that group set, type `spring-boot-starter-` inside `<artifactId>`: the starters are offered
- [ ] Inside `<version>`, the downloaded versions are offered, newest first
- [ ] Type `${ja` inside a `<version>`: `java.version` is offered and inserted with the closing `}`
- [ ] The project's own `<groupId>` at the top offers nothing (expected)

## Reloading the project (`pom.xml`, needs Zed's XML extension)
- [ ] The language server log shows `Index directory of this project: ...` at the start
- [ ] Code actions (cmd-.) anywhere in `pom.xml` offer "Reload project". Picking it shows "Importing project" in the status bar, then "Project reloaded."
- [ ] Add a dependency whose version Spring Boot manages, without `<version>` (for example `com.google.code.gson:gson`), and save: "pom.xml changed. Reload the project to apply the change?" appears. "Reload project" imports again, after that `com.google.gson.Gson` completes in a Java file
- [ ] Save `pom.xml` again without a change: no question. Change and save again, pick "Don't ask again": no more questions until the server restarts
- [ ] After editing `pom.xml`, the code actions of a Java file end with "Reload project", until the import starts
- [ ] Break it: add a dependency without a managed version and without `<version>` (for example `org.example:missing`) and reload. The message says "The project import failed:" with the Maven error lines ("'dependencies.dependency.version' ... is missing"), and has a "Reload project" button. The `<dependency>` line is marked as an error (source `Maven`) and listed in the diagnostics panel (cmd-shift-m)
- [ ] Still broken: the code actions of any Java file end with "Reload project"
- [ ] Fix it and press "Reload project" on the message: the import succeeds and the error mark on `pom.xml` is gone
- [ ] Break it with a typo in a tag (`<dependecy>`): the error is marked on that line too

## Run and debug
- [ ] Gutter Debug on `ShopApplication.main` starts the app (log shows Hibernate SQL)
- [ ] `curl localhost:8080/api/customers` returns Ada and Grace
- [ ] Breakpoint in `CustomerController.active` is hit by the curl call, variables visible
- [ ] Step into `service.activeCustomers()` and into the Spring Data proxy call
- [ ] Gutter Debug on `CustomerRepositoryTest.findBigSpenders` runs the test
- [ ] Stop the debug session, port 8080 is free again (`lsof -i :8080`)
