package dev.example.lombok;

import java.math.BigDecimal;

import lombok.RequiredArgsConstructor;
import lombok.extern.slf4j.Slf4j;

/** {@code @RequiredArgsConstructor} for the final field and an SLF4J logger. */
@Slf4j
@RequiredArgsConstructor
public class OrderService {
    private final String shopName;

    public Money total(Order order, BigDecimal pricePerItem) {
        LOG.info("{}: order {} for {}", shopName, order.getId(), order.getCustomer().getName());
        Money total = new Money(BigDecimal.ZERO, "EUR");
        for (Product product : order.getProducts()) {
            total = total.plus(new Money(pricePerItem, "EUR"));
        }
        return total;
    }
}
