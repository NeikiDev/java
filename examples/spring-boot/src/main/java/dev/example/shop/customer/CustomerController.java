package dev.example.shop.customer;

import jakarta.validation.Valid;
import jakarta.validation.constraints.Email;
import jakarta.validation.constraints.NotBlank;
import org.springframework.beans.factory.annotation.Value;
import org.springframework.http.HttpStatus;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RequestBody;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RequestParam;
import org.springframework.web.bind.annotation.ResponseStatus;
import org.springframework.web.bind.annotation.RestController;

import java.util.List;

@RestController
@RequestMapping("/api/customers")
public class CustomerController {

    private final CustomerService service;
    private final String greeting;

    public CustomerController(CustomerService service, @Value("${shop.greeting}") String greeting) {
        this.service = service;
        this.greeting = greeting;
    }

    @GetMapping
    public List<CustomerView> active() {
        return service.activeCustomers().stream().map(CustomerView::of).toList();
    }

    @GetMapping("/search")
    public List<CustomerView> search(@RequestParam String name) {
        return service.search(name).stream().map(CustomerView::of).toList();
    }

    @GetMapping("/hello")
    public String hello() {
        return greeting;
    }

    @PostMapping
    @ResponseStatus(HttpStatus.CREATED)
    public CustomerView register(@Valid @RequestBody RegisterRequest request) {
        return CustomerView.of(service.register(request.name(), request.email()));
    }

    public record RegisterRequest(@NotBlank String name, @Email @NotBlank String email) {
    }

    public record CustomerView(Long id, String name, String email) {
        static CustomerView of(Customer customer) {
            return new CustomerView(customer.getId(), customer.getName(), customer.getEmail());
        }
    }
}
