# Lombok with the IntelliJ LSP: test checklist

This project uses the common Lombok annotations: `@Data` (`Product`), `@Value`, `@NonNull` and `@With` (`Money`), `@Builder` with `@Singular` and `@Builder.Default` (`Order`), class accessors with an opt-out (`Customer`), `@RequiredArgsConstructor` and `@Slf4j` (`OrderService`). `lombok.config` renames the logger to `LOG`.

Lombok is understood by the IntelliJ server itself (like IntelliJ IDEA with its Lombok plugin), not by this extension. The proxy only makes sure its own "Generate ..." code actions do not duplicate what Lombok already writes. Most checks below test the server, so note what fails. Undo each "break it" edit after checking it.

Run it on the command line first, so you know the project is fine: `mvn test`, and `mvn compile exec:java -Dexec.mainClass=dev.example.lombok.App`.

## Import
- [ ] Maven import finishes (LSP log, `intellij`), no red squiggles on `import lombok...`
- [ ] `App.java` has no errors: `new Product("KB-1")`, `setName`, `Order.builder()`, `toBuilder()`, `withCurrency` and `getLoyaltyPoints` all resolve
- [ ] `OrderService.java`: `LOG` resolves (named by `lombok.config`, the default would be `log`)
- [ ] No "unused field" warning on `Product.stock` or `Customer.loyaltyPoints` (Lombok reads them)

## Completion
- [ ] `keyboard.` in `App.main` lists `getName`, `setName`, `getStock`, `isActive`, `getSku` but no `setSku` (final field)
- [ ] `Order.builder().` lists `id`, `customer`, `product`, `products`, `clearProducts`, `status`, `build`
- [ ] `new Money(BigDecimal.ONE, "EUR").` lists `getAmount`, `getCurrency`, `withCurrency`, `plus`, and no setters
- [ ] `ada.` lists `getName`, `getEmail`, `setLoyaltyPoints`, but no `getPasswordHash` (`AccessLevel.NONE`)
- [ ] In `OrderService.total`, `LOG.` lists `info`, `debug`, `warn`

## Navigation and hover
- [ ] Hover on `keyboard.getName()` shows the generated method's signature
- [ ] Go to definition on `getName()` in `App.java` jumps to the field `name` in `Product.java` (or to `@Data`)
- [ ] Go to definition on `Order.builder()` jumps into `Order.java`
- [ ] Find references on the field `Product.name` includes the `setName` call in `App.java`
- [ ] Document outline of `Product.java`: note whether generated members are listed

## Refactoring
- [ ] Rename the field `Product.stock` to `quantity` (F2): `setStock` in `App.java` becomes `setQuantity`
- [ ] Rename it back

## Diagnostics (break it)
- [ ] In `App.java` call `keyboard.setSku("X")`: error, there is no setter for a final field
- [ ] Call `ada.getPasswordHash()`: error, the getter is turned off
- [ ] Call `new Money(BigDecimal.ONE, "EUR").setCurrency("USD")`: error, `@Value` makes it immutable
- [ ] Remove `@Data` from `Product`: errors on every `set...` call in `App.java`, they come back when you undo

## Code actions (cmd-.)
- [ ] In `Product` (`@Data`): only "Generate constructor" is offered from this extension, no getters, setters or `equals()`
- [ ] In `Money` (`@Value`): none of "Generate getters", "Generate setters", "Generate constructor", "Generate equals() and hashCode()"
- [ ] In `Customer`: none of the extension's "Generate ..." actions, also not on `passwordHash` (`AccessLevel.NONE` means it should have no accessors)
- [ ] In `OrderService` (`@RequiredArgsConstructor` only): "Generate getters" and "Generate equals() and hashCode()" are offered
- [ ] Quick fixes from IntelliJ's Lombok plugin, if shown (for example "Replace with @Getter" on a handwritten getter): note which appear

## Debugging
- [ ] Breakpoint in `OrderService.total`, then "Debug Lombok App (IntelliJ)" from `.zed/debug.json` stops there
- [ ] Variables show `order` with `id`, `customer`, `products`, `status`
- [ ] Step into `total.plus(...)` reaches `Money.plus`
- [ ] Gutter Debug on `LombokTest.builderFillsDefaultsAndLists` runs the single test (the server compiles with Lombok as annotation processor)

## Compare with JDTLS
Switch to JDTLS (`"language_servers": ["jdtls", "!intellij", "..."]` in `.zed/settings.json`) with `lombok_support` on (the default). The import, completion and diagnostics checks above should give the same result.
