package dev.example.demo;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.CsvSource;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

class GreeterTest {

    private final Greeter greeter = new Greeter("Hello");

    @Test
    void greetsByName() {
        assertEquals("Hello, Ada!", greeter.greet(new Person("Ada", 36)));
    }

    @Test
    void shoutsInUpperCase() {
        assertEquals("HELLO, ADA!", greeter.shout(new Person("Ada", 36)));
    }

    @ParameterizedTest
    @CsvSource({"Ada, 36", "Grace, 45"})
    void adultsAreAdults(String name, int age) {
        assertTrue(new Person(name, age).isAdult());
    }
}
