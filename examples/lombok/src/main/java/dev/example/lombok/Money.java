package dev.example.lombok;

import java.math.BigDecimal;

import lombok.NonNull;
import lombok.Value;
import lombok.With;

/** {@code @Value}: an immutable class, all fields private and final. */
@Value
public class Money {
    @NonNull BigDecimal amount;
    @With @NonNull String currency;

    public Money plus(Money other) {
        if (!currency.equals(other.getCurrency())) {
            throw new IllegalArgumentException("Currencies differ: " + currency + ", " + other.getCurrency());
        }
        return new Money(amount.add(other.getAmount()), currency);
    }
}
