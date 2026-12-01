package dev.example.shop.customer;

import org.springframework.stereotype.Service;
import org.springframework.transaction.annotation.Transactional;

import java.util.List;

@Service
@Transactional(readOnly = true)
public class CustomerService {

    private final CustomerRepository customers;

    public CustomerService(CustomerRepository customers) {
        this.customers = customers;
    }

    public List<Customer> activeCustomers() {
        return customers.findByActiveTrueOrderByNameAsc();
    }

    public List<Customer> search(String name) {
        return customers.searchByName(name);
    }

    @Transactional
    public Customer register(String name, String email) {
        customers.findByEmail(email).ifPresent(existing -> {
            throw new IllegalArgumentException("Email already registered: " + email);
        });
        return customers.save(new Customer(name, email));
    }
}
