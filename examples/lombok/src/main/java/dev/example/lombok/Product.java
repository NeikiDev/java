package dev.example.lombok;

import lombok.Data;

/**
 * {@code @Data}: getters, setters for the non-final fields, a constructor for
 * the final ones, {@code equals}, {@code hashCode} and {@code toString}.
 */
@Data
public class Product {
    private final String sku;
    private String name;
    private int stock;
    private boolean active;
}
