import my_depend;
import std;

int main() {
  if (my_function(2, 3) != 5) {
    std::cout << "fail\n";
    return 1;
  }

  if (my_function(4, 5) != 9) {
    std::cout << "fail\n";
    return 1;
  }

  return 0;
}
