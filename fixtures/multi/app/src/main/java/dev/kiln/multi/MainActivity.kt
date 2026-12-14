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
            setOnClickListener { Log.i("KilnMulti", Greeter.greet("tap")) }
        })
    }
}
