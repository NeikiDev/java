package dev.example.shop.customer;

import org.springframework.data.jpa.repository.JpaRepository;
import org.springframework.data.jpa.repository.Query;
import org.springframework.data.repository.query.Param;

import java.math.BigDecimal;
import java.util.List;
import java.util.Optional;

public interface CustomerRepository extends JpaRepository<Customer, Long> {

    Optional<Customer> findByEmail(String email);

    List<Customer> findByActiveTrueOrderByNameAsc();

    @Query("select c from Customer c where lower(c.name) like lower(concat('%', :name, '%'))")
    List<Customer> searchByName(@Param("name") String name);

    @Query("select distinct c from Customer c join c.orders o where o.total >= :minimum")
    List<Customer> findBigSpenders(@Param("minimum") BigDecimal minimum);
}
