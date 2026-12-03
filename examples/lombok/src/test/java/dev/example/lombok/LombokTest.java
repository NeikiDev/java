package dev.example.lombok;

import java.math.BigDecimal;

import org.junit.jupiter.api.Test;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;

class LombokTest {

    @Test
    void dataComparesAllFields() {
        Product a = new Product("KB-1");
        Product b = new Product("KB-1");
        assertEquals(a, b);
        b.setStock(3);
        assertNotEquals(a, b);
    }

    @Test
    void customersAreEqualByEmail() {
        assertEquals(
                new Customer("Ada", "ada@example.dev", "x", 1),
                new Customer("Ada L.", "ada@example.dev", "y", 2));
    }

    @Test
    void builderFillsDefaultsAndLists() {
        Order order = Order.builder().id(7).product(new Product("A")).product(new Product("B")).build();
        assertEquals(Order.Status.NEW, order.getStatus());
        assertEquals(2, order.getProducts().size());
    }

    @Test
    void moneyChecksForNull() {
        assertThrows(NullPointerException.class, () -> new Money(null, "EUR"));
        assertEquals(new BigDecimal("3"), new Money(BigDecimal.ONE, "EUR").plus(new Money(BigDecimal.TWO, "EUR")).getAmount());
    }
}
