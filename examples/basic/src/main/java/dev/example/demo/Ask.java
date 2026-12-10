package dev.example.demo;

import java.util.Scanner;

public class Ask {

    public static void main(String[] args) {
        Scanner in = new Scanner(System.in);
        System.out.println("What is your name?");
        String name = in.nextLine();
        System.out.println("Hello, " + name + "!");

        System.out.println("How old are you?");
        int age = Integer.parseInt(in.nextLine().trim());
        System.out.println(name + " is " + age + " years old.");
    }
}
