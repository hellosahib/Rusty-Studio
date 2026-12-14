package dev.kiln.hello
import android.app.Activity
import android.os.Bundle
import android.util.Log
import android.widget.TextView
class MainActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Log.i("KilnHello", "onCreate")
        setContentView(TextView(this).apply { text = "Hello" })
    }
}
