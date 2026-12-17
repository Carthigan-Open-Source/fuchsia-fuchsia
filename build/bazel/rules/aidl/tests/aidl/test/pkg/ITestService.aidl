package test.pkg;

import test.pkg.ChildParcelable;

interface ITestService {
    void ping(in ChildParcelable data);
}
