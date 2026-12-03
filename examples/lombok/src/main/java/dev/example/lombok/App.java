package dev.example.lombok;

import java.math.BigDecimal;

public class App {

    public static void main(String[] args) {
        Product keyboard = new Product("KB-1");
        keyboard.setName("Keyboard");
        keyboard.setStock(12);
        keyboard.setActive(true);

        Product mouse = new Product("MS-2");
        mouse.setName("Mouse");

        Customer ada = new Customer("Ada", "ada@example.dev", "x", 120);

        Order order = Order.builder()
                .id(1)
                .customer(ada)
                .product(keyboard)
                .product(mouse)
                .build();
        Order paid = order.toBuilder().status(Order.Status.PAID).build();

        var service = new OrderService("Zed Shop");
        Money total = service.total(paid, new BigDecimal("19.90"));

        System.out.println(paid);
        System.out.println(total + " / " + total.withCurrency("USD").getCurrency());
        System.out.println(keyboard.isActive() + " " + ada.getLoyaltyPoints());
    }
}
