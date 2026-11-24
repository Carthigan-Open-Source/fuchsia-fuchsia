# my-driver-cpp

TODO: Brief overview of the driver.

## Bind rules and component manifest

The driver's bind rules and component manifest are defined in
`meta/my_driver_cpp.dml`. The build generates them from that file
and checks that they match the checked-in `meta/my_driver_cpp.bind` and
`meta/my_driver_cpp.cml`. After you change the DML file, build the driver
and follow the instructions printed by the failing golden check to update them.

## Testing

Unit tests for my-driver-cpp are available in the `my_driver_cpp_test`
package.

```
$ fx test my_driver_cpp_test
```

