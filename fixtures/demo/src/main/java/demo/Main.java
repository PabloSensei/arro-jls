package demo;

import java.util.List;

public class Main {
    private final String greeting = "hello";

    public static void main(String[] args) {
        Main app = new Main();
        app.print(List.of("world"));
    }

    void print(List<String> names) {
        for (String name : names) {
            System.out.println(greeting + ", " + name);
        }
    }
}
