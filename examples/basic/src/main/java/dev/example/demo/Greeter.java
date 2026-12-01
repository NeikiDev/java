package dev.example.demo;

public class Greeter {

    private final String salutation;

    public Greeter(String salutation) {
        this.salutation = salutation;
    }

    public String greet(Person person) {
        return salutation + ", " + person.name() + "!";
    }

    public String shout(Person person) {
        return greet(person).toUpperCase();
    }
}
