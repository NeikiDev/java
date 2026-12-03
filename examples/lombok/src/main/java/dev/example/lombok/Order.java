package dev.example.lombok;

import java.util.List;

import lombok.Builder;
import lombok.Getter;
import lombok.Singular;
import lombok.ToString;

/** {@code @Builder} with a list filled one element at a time and a default. */
@Getter
@Builder(toBuilder = true)
@ToString
public class Order {
    private final long id;
    private final Customer customer;
    @Singular
    private final List<Product> products;
    @Builder.Default
    private final Status status = Status.NEW;

    public enum Status {
        NEW,
        PAID,
        SHIPPED
    }
}
