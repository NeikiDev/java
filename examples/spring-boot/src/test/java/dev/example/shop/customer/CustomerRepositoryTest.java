package dev.example.shop.customer;

import org.junit.jupiter.api.Test;
import org.springframework.beans.factory.annotation.Autowired;
import org.springframework.boot.test.context.SpringBootTest;
import org.springframework.transaction.annotation.Transactional;

import java.math.BigDecimal;

import static org.assertj.core.api.Assertions.assertThat;

@SpringBootTest
@Transactional
class CustomerRepositoryTest {

    @Autowired
    private CustomerRepository customers;

    @Test
    void findsCustomersByEmail() {
        assertThat(customers.findByEmail("ada@example.dev"))
                .map(Customer::getName)
                .contains("Ada Lovelace");
    }

    @Test
    void searchesNamesCaseInsensitively() {
        assertThat(customers.searchByName("hopper"))
                .extracting(Customer::getName)
                .containsExactly("Grace Hopper");
    }

    @Test
    void findsBigSpenders() {
        assertThat(customers.findBigSpenders(new BigDecimal("100")))
                .extracting(Customer::getEmail)
                .containsExactly("ada@example.dev");
    }
}
