package dev.kiln.multi
import android.app.Activity
import android.os.Bundle
import android.util.Log
import android.widget.Button
import dev.kiln.core.Greeter
class MainActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Log.i("KilnMulti", "onCreate")
        setContentView(Button(this).apply {
            text = "Greet"
            setOnClickListener { Log.i("KilnMulti", Greeter.greet("tap")); Log.i("KilnMulti", "next ${Counter().next(1)}") }
        })
    }
}

class Counter {
    fun next(n: Int): Int {
        val m = n + 1
        return m
    }
}
