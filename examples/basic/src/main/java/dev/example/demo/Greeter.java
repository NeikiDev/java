package dev.example.demo;

public class Greeter {

    public static final String NOT_A_TAG = "// TODO in a string is not a tag";

    private final String salutation;

    public Greeter(String salutation) {
        this.salutation = salutation;
    }

    public String greet(Person person) {
        return salutation + ", " + person.name() + "!";
    }

    // TODO: greet in the person's language
    public String shout(Person person) {
        /* FIXME toUpperCase() depends on the default locale */
        return greet(person).toUpperCase();
    }
}
