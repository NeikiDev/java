package dev.example.shop;

import dev.example.shop.customer.Customer;
import dev.example.shop.customer.CustomerRepository;
import dev.example.shop.order.PurchaseOrder;
import org.springframework.boot.CommandLineRunner;
import org.springframework.context.annotation.Bean;
import org.springframework.context.annotation.Configuration;

import java.math.BigDecimal;

@Configuration
public class DemoData {

    @Bean
    CommandLineRunner seed(CustomerRepository customers) {
        return args -> {
            Customer ada = new Customer("Ada Lovelace", "ada@example.dev");

            ada.addOrder(new PurchaseOrder(new BigDecimal("199.90")));
            ada.addOrder(new PurchaseOrder(new BigDecimal("15.00")));

            Customer grace = new Customer("Grace Hopper", "grace@example.dev");
            grace.addOrder(new PurchaseOrder(new BigDecimal("42.00")));

            customers.save(ada);
            customers.save(grace);
        };
    }
}
