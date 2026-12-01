package dev.example.demo;

import com.google.gson.Gson;
import com.google.gson.GsonBuilder;

import java.util.List;

public class App {

    public static void main(String[] args) {
        var greeter = new Greeter("Hello");
        List<Person> people = List.of(
                new Person("Ada", 36),
                new Person("Linus", 28),
                new Person("Grace", 45)
        );

        for (Person person : people) {
            String line = greeter.greet(person);
            System.out.println(line);
        }

        var adults = people.stream()
                .filter(Person::isAdult)
                .map(Person::name)
                .toList();

        Gson gson = new GsonBuilder().setPrettyPrinting().create();
        System.out.println(gson.toJson(adults));

        int unused = 42;
    }
}
