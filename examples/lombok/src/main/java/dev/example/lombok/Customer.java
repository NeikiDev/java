package dev.example.lombok;

import lombok.AccessLevel;
import lombok.AllArgsConstructor;
import lombok.EqualsAndHashCode;
import lombok.Getter;
import lombok.NoArgsConstructor;
import lombok.Setter;
import lombok.ToString;

/**
 * Accessors on the class, turned off for one field, {@code equals} over the
 * email only and a {@code toString} without the password hash.
 */
@Getter
@Setter
@NoArgsConstructor
@AllArgsConstructor
@EqualsAndHashCode(onlyExplicitlyIncluded = true)
@ToString
public class Customer {
    private String name;
    @EqualsAndHashCode.Include
    private String email;
    @Getter(AccessLevel.NONE)
    @Setter(AccessLevel.NONE)
    @ToString.Exclude
    private String passwordHash;
    private int loyaltyPoints;
}
