package dev.kiln.core;

import static org.junit.Assert.assertEquals;

import org.junit.Test;

public class GreeterTest {
    @Test
    public void greets() {
        assertEquals("Hello, tap", Greeter.greet("tap"));
    }
}
